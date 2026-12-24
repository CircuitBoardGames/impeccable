//! JS: live/source-search.mjs, lib/template-extensions.mjs (the live
//! subset), lib/is-generated.mjs. The project-source walk wrap and accept
//! share, the template-extension list it matches, and the generated-file
//! guard (git check-ignore + header markers).

use crate::util::{exists, is_dir, jsp, read_json, safe_read};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;

/// JS: SOURCE_SEARCH_DIRS
pub const SOURCE_SEARCH_DIRS: [&str; 9] = [
    "src",
    "app",
    "pages",
    "components",
    "public",
    "views",
    "templates",
    "lib",
    ".",
];

/// JS: NEVER_SOURCE_DIRS
pub const NEVER_SOURCE_DIRS: [&str; 3] = ["node_modules", ".git", ".impeccable"];

const MAX_DEPTH: usize = 5;

/// JS: LIVE_TEMPLATE_EXTENSIONS
pub const LIVE_TEMPLATE_EXTENSIONS: [&str; 9] = [
    ".html", ".jsx", ".tsx", ".vue", ".svelte", ".astro", ".ex", ".heex", ".eex",
];

/// `fs.readdirSync(dir, { withFileTypes: true })` as libuv returns it: sorted
/// by `strcmp` on the name (uv_fs_scandir sorts). A symlink is neither a file
/// nor a directory.
pub struct DirEnt {
    pub name: String,
    pub is_file: bool,
    pub is_dir: bool,
}

pub fn read_dir_sorted(dir: &str) -> Option<Vec<DirEnt>> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut out: Vec<DirEnt> = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let (is_file, is_dir) = match e.file_type() {
            Ok(t) if t.is_symlink() => (false, false),
            Ok(t) => (t.is_file(), t.is_dir()),
            Err(_) => (false, false),
        };
        out.push(DirEnt {
            name,
            is_file,
            is_dir,
        });
    }
    out.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    Some(out)
}

/// JS: normalizeExtensionEntries(entries) → the `.ext` strings only.
fn normalize_extension_entries(entries: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(Value::Array(list)) = entries else {
        return out;
    };
    for entry in list {
        let raw = match entry {
            Value::String(s) => Some(s.as_str()),
            Value::Object(o) => o.get("ext").and_then(|v| v.as_str()),
            _ => None,
        };
        let Some(raw) = raw else { continue };
        let mut ext = impeccable_core::js::trim(raw).to_lowercase();
        if ext.is_empty() {
            continue;
        }
        if !ext.starts_with('.') {
            ext = format!(".{}", ext);
        }
        out.push(ext);
    }
    out
}

/// JS: resolveLiveTemplateExtensions(cwd)
pub fn resolve_live_template_extensions(cwd: &str) -> Vec<String> {
    let mut configured: Vec<String> = Vec::new();
    for name in ["config.json", "config.local.json"] {
        let raw = read_json(&jsp::join(&[cwd, ".impeccable", name]));
        if let Some(Value::Object(o)) = raw {
            if let Some(Value::Object(det)) = o.get("detector") {
                configured.extend(normalize_extension_entries(det.get("extensions")));
            }
        }
    }
    let mut out: Vec<String> = LIVE_TEMPLATE_EXTENSIONS
        .iter()
        .map(|s| s.to_string())
        .collect();
    for ext in configured {
        if out.contains(&ext) {
            continue;
        }
        out.push(ext);
    }
    out
}

/// JS: matchesTemplateExtension(filePath, extensions)
pub fn matches_template_extension(file_path: &str, extensions: &[String]) -> bool {
    let name = jsp::basename(file_path).to_lowercase();
    if name.is_empty() {
        return false;
    }
    let name_len = name.encode_utf16().count();
    for ext in extensions {
        let ext_len = ext.encode_utf16().count();
        if name_len > ext_len && name.ends_with(ext.as_str()) {
            return true;
        }
    }
    false
}

/// JS: isGeneratedFile(filePath, { cwd })
pub fn is_generated_file(file_path: &str, cwd: &str) -> bool {
    let abs = if jsp::is_absolute(file_path) {
        file_path.to_string()
    } else {
        jsp::resolve(cwd, &[file_path])
    };
    if is_git_ignored(&abs, cwd) {
        return true;
    }
    has_generated_header(&abs)
}

fn is_git_ignored(abs: &str, cwd: &str) -> bool {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["check-ignore", "--quiet", abs])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    impeccable_common::proc::hide_window(&mut cmd);
    let status = cmd.status();
    matches!(status, Ok(s) if s.success())
}

static HEADER_MARKERS: Lazy<Vec<Regex>> = Lazy::new(|| {
    vec![
        Regex::new(r"(?i)@generated(?-u:\b)").unwrap(),
        Regex::new(&format!(
            r"(?-u:\b)GENERATED{}+FILE(?-u:\b)",
            impeccable_core::js::WS
        ))
        .unwrap(),
        Regex::new(r"(?i)(?-u:\b)AUTO-?GENERATED(?-u:\b)").unwrap(),
        Regex::new(&format!(
            r"(?i)(?-u:\b)DO{ws}+NOT{ws}+EDIT(?-u:\b)",
            ws = impeccable_core::js::WS
        ))
        .unwrap(),
    ]
});

fn has_generated_header(abs: &str) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(abs) else {
        return false;
    };
    let mut buf = vec![0u8; 300];
    let mut read = 0;
    loop {
        match f.read(&mut buf[read..]) {
            Ok(0) => break,
            Ok(n) => {
                read += n;
                if read >= 300 {
                    break;
                }
            }
            Err(_) => return false,
        }
    }
    let head = String::from_utf8_lossy(&buf[..read]);
    HEADER_MARKERS.iter().any(|re| re.is_match(&head))
}

/// JS: findSourceFile({ query, cwd, extensions, skipDirs, fileFilter }).
/// Returns the absolute path of the first template file whose contents
/// include `query`.
pub fn find_source_file(
    query: &str,
    cwd: &str,
    extensions: &[String],
    skip_dirs: &[&str],
    file_filter: &dyn Fn(&str) -> bool,
) -> Option<String> {
    let mut seen: Vec<String> = Vec::new();
    for dir in SOURCE_SEARCH_DIRS {
        let abs_dir = jsp::join(&[cwd, dir]);
        if !exists(&abs_dir) || !may_search(&abs_dir, cwd) {
            continue;
        }
        if let Some(r) = walk(
            &abs_dir,
            query,
            extensions,
            skip_dirs,
            file_filter,
            &mut seen,
            0,
        ) {
            return Some(r);
        }
    }
    None
}

/// impeccable#97: whether a search may start at `dir`, one of its named folders, its links followed. A monorepo has
/// `components -> ../packages/ui`; a checkout can also commit `src -> ../other-project`, and give its own page the ids
/// of a page there, so that a click on the one names the other's file. The folder must end up in the project, or in the
/// git repository the project is in, and not under `.git/`. Below these folders the searches follow no link. A project
/// with no `.git` of its own, inside a repository (an archive unpacked in a home folder that is one), counts as part of it.
pub fn may_search(dir: &str, cwd: &str) -> bool {
    place_in_repo(dir, cwd).is_some_and(|rel| {
        !rel.components()
            .any(|c| crate::svelte_component::is_git_name(c.as_os_str()))
    })
}

/// The nearest folder around `p` that is a repository: a submodule, or another checkout inside this one, is one of its own.
fn repo_of(p: &std::path::Path) -> Option<std::path::PathBuf> {
    p.ancestors()
        .find(|d| std::fs::symlink_metadata(d.join(".git")).is_ok())
        .map(|d| d.to_path_buf())
}

/// Where `dir` is in the project or in its repository, its links followed. None if it is in neither.
fn place_in_repo(dir: &str, cwd: &str) -> Option<std::path::PathBuf> {
    let (Ok(root), Ok(real)) = (std::fs::canonicalize(cwd), std::fs::canonicalize(dir)) else {
        return None;
    };
    let base = if real.starts_with(&root) {
        root
    } else {
        match (repo_of(&root), repo_of(&real)) {
            (Some(ours), Some(theirs)) if ours == theirs => ours,
            _ => return None,
        }
    };
    real.strip_prefix(&base).ok().map(|rel| rel.to_path_buf())
}

/// Whether `file` is named in the project, its repository or, where there is none, its workspace (an unpacked archive has no `.git`),
/// and a link leads it out of there or into `.git/`: a checkout can commit one to any file of the user (impeccable#92). A file that is
/// named outside, by the user's own settings, is not judged. Also true for one that is missing.
pub fn leads_out(file: &str, cwd: &str, env: &crate::util::Env) -> bool {
    use std::path::{Path, PathBuf};
    let named = jsp::resolve(cwd, &[file]);
    let workspace = |root: &Path| impeccable_context::context::find_monorepo_root(root.to_str()?, env).map(PathBuf::from);
    // Each of them: a `.git` that is a link to nothing ends the repository here, and not the search for a `DESIGN.md`.
    let around = |root: &Path| [repo_of(root), workspace(root), Some(root.to_path_buf())].into_iter().flatten().any(|at| Path::new(&named).starts_with(at));
    let real_cwd = std::fs::canonicalize(cwd).ok();
    let inside = [real_cwd.as_deref(), Some(Path::new(cwd))].into_iter().flatten().any(around);
    if !inside {
        return false;
    }
    let in_workspace = || {
        let real = std::fs::canonicalize(&named).ok()?;
        let base = workspace(real_cwd.as_deref()?)?;
        (repo_of(&base).is_none() && repo_of(&real).is_none()).then(|| real.strip_prefix(&base).ok().map(Path::to_path_buf))?
    };
    !place_in_repo(&named, cwd)
        .or_else(in_workspace)
        .is_some_and(|rel| !rel.components().any(|c| crate::svelte_component::is_git_name(c.as_os_str())))
}

/// Whether a path component names one of `NEVER_SOURCE_DIRS`, on a filesystem that ignores case or trailing dots too.
fn is_never_source(name: &str) -> bool {
    let name = name.trim_end_matches(['.', ' ']);
    NEVER_SOURCE_DIRS.iter().any(|never| never.eq_ignore_ascii_case(name))
}

/// impeccable#103: whether a file named by the page or by the agent may be named to the agent, read, and rolled back:
/// the rule above, for a file that may be missing. The page's author chooses the name, so it is judged as the filesystem
/// reads it (`src/../x`, with `src` a link, is beside the link's target) and as text, which is how the rest reads it. The
/// live state is no source, by any name: a rollback that writes it back takes the edits staged since, and `server.json` has
/// the token.
pub fn may_name(file: &str, cwd: &str) -> bool {
    let at = std::path::Path::new(cwd).join(file);
    let text = jsp::resolve(cwd, &[file]);
    // By its text first: on Windows, to ask the disk about `\\host\share` is to sign in there, and `/net/host` can be alike.
    // The folders in another case are the same ones on macOS and Windows.
    let same = |p: &std::path::Path| {
        if cfg!(any(windows, target_os = "macos")) { p.to_string_lossy().to_lowercase().into() } else { p.to_path_buf() }
    };
    let named = same(std::path::Path::new(&text));
    let root = std::path::PathBuf::from(cwd);
    let near = [std::fs::canonicalize(&root).ok(), Some(root)].into_iter().flatten().any(|root| {
        named.starts_with(same(&root)) || repo_of(&root).is_some_and(|repo| named.starts_with(same(&repo)))
    });
    // A project that is on a share itself names its files so.
    let on_share = |f: &str| f.len() > 1 && f.bytes().take(2).all(|b| matches!(b, b'/' | b'\\'));
    if !near || (on_share(file) && !on_share(cwd)) || jsp::relative("/", cwd, &text).split(['/', '\\']).any(is_never_source) {
        return false;
    }
    let never = |c: std::path::Component| c.as_os_str().to_str().is_some_and(is_never_source);
    // A missing file is judged by the nearest folder that is there. A link to nowhere leads nobody can say where. What is
    // not there yet may not become a `.git` either, which its text said above: a rollback that writes `web/.git` makes `web` a
    // repository with its own hooks.
    let judge = |p: &std::path::Path| {
        let there = p.ancestors().find(|a| std::fs::symlink_metadata(a).is_ok()).and_then(|a| a.to_str());
        there.and_then(|a| place_in_repo(a, cwd)).is_some_and(|rel| !rel.components().any(never))
    };
    judge(&at) && judge(std::path::Path::new(&text))
}

/// What an answer that found nothing adds: a skipped folder looks like the project's source, and the agent goes on to look
/// by hand. The names are of the list above, not the checkout's.
pub fn skipped_folders_hint(cwd: &str) -> String {
    let skipped: Vec<&str> = SOURCE_SEARCH_DIRS
        .into_iter()
        .filter(|dir| {
            let dir = jsp::join(&[cwd, dir]);
            exists(&dir) && !may_search(&dir, cwd)
        })
        .collect();
    if skipped.is_empty() {
        return String::new();
    }
    format!(
        " Not searched, because it is a link that leaves this git repository: {}. Edit nothing there, and tell the user if the element may be there.",
        skipped.join(", ")
    )
}

/// impeccable#91: whether the search above can leave the project. It follows a link only at one of the directories it
/// starts from.
pub fn source_search_leaves(cwd: &str) -> bool {
    let Ok(root) = std::fs::canonicalize(cwd) else {
        return true;
    };
    SOURCE_SEARCH_DIRS.iter().any(|dir| {
        let dir = jsp::join(&[cwd, dir]);
        std::fs::canonicalize(&dir).is_ok_and(|real| !real.starts_with(&root)) && may_search(&dir, cwd)
    })
}

fn walk(
    dir: &str,
    query: &str,
    extensions: &[String],
    skip: &[&str],
    file_filter: &dyn Fn(&str) -> bool,
    seen: &mut Vec<String>,
    depth: usize,
) -> Option<String> {
    if depth > MAX_DEPTH {
        return None;
    }
    let real = std::fs::canonicalize(dir).ok()?;
    let real = real.to_string_lossy().into_owned();
    if seen.contains(&real) {
        return None;
    }
    seen.push(real);
    let entries = read_dir_sorted(dir)?;
    for entry in &entries {
        if !entry.is_file {
            continue;
        }
        if !matches_template_extension(&entry.name, extensions) {
            continue;
        }
        let file_path = jsp::join(&[dir, &entry.name]);
        if !file_filter(&file_path) {
            continue;
        }
        if let Some(text) = safe_read(&file_path) {
            if text.contains(query) {
                return Some(file_path);
            }
        }
    }
    for entry in &entries {
        if !entry.is_dir {
            continue;
        }
        if skip.contains(&entry.name.as_str()) {
            continue;
        }
        let sub = jsp::join(&[dir, &entry.name]);
        if !is_dir(&sub) {
            continue;
        }
        if let Some(r) = walk(&sub, query, extensions, skip, file_filter, seen, depth + 1) {
            return Some(r);
        }
    }
    None
}

#[cfg(all(test, unix))]
mod link_tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn tree(name: &str, dirs: &[&str]) -> std::path::PathBuf {
        let tmp = std::env::temp_dir().join(format!("impeccable-search-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        for d in dirs {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        std::fs::canonicalize(&tmp).unwrap()
    }

    #[test]
    fn a_search_folder_may_lead_only_to_the_project_or_its_own_repository() {
        let dirs = [
            "mono/.git/hooks", "mono/app/.impeccable", "mono/app/web", "mono/packages/ui", "mono/vendored/.git", "mono/vendored/ui",
            "mono/Mono.git", "mono/submodule/ui", "other/.git", "other/src", "plain/app/web", "plain/beside",
        ];
        let tmp = tree("may", &dirs);
        // A submodule, or a linked worktree, has a file there.
        std::fs::write(tmp.join("mono/submodule/.git"), "gitdir: ../.git/modules/submodule\n").unwrap();
        for (app, target, may) in [
            ("mono/app", "web", true),
            ("mono/app", "..", true),
            ("mono/app", "../packages/ui", true),
            ("mono/app", "../Mono.git", true),
            ("mono/app", "../vendored/ui", false),
            ("mono/app", "../submodule/ui", false),
            ("mono/app", "../../other/src", false),
            ("mono/app", "../..", false),
            ("mono/app", "../.git/hooks", false),
            ("mono/app", "missing", false),
            // The repository itself is the project here.
            ("mono", ".git/hooks", false),
            ("mono", "vendored/ui", true),
            // With no repository, only the project.
            ("plain/app", "web", true),
            ("plain/app", "../beside", false),
            ("plain/app", "../../other/src", false),
        ] {
            let app_dir = tmp.join(app);
            let link = app_dir.join("src");
            symlink(target, &link).unwrap();
            let (cwd, dir) = (app_dir.to_str().unwrap(), link.to_str().unwrap());
            assert_eq!(may_search(dir, cwd), may, "{app}/src -> {target}");
            // Whether the search can leave the project, for a journal's event: only through a link it follows.
            let leaves = may && target.starts_with("..");
            assert_eq!(source_search_leaves(cwd), leaves, "leaves: {app}/src -> {target}");
            std::fs::remove_file(&link).unwrap();
        }
        // An ordinary folder, and the project folder reached through a link.
        std::fs::create_dir(tmp.join("mono/app/src")).unwrap();
        symlink("mono/app", tmp.join("alias")).unwrap();
        for cwd in ["mono/app", "alias"] {
            let cwd = tmp.join(cwd);
            for dir in ["src", "."] {
                assert!(may_search(cwd.join(dir).to_str().unwrap(), cwd.to_str().unwrap()), "{cwd:?} {dir}");
            }
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// impeccable#103. `app/src` leads to another repository and `app/ui` to a folder of its own.
    #[test]
    fn a_file_may_be_named_only_in_the_project_or_its_own_repository() {
        let tmp = tree("name", &["mono/.git/hooks", "mono/app/web/deep/deeper", "mono/ui", "other/.git", "other/sub"]);
        for f in ["mono/app/index.html", "mono/ui/a.html", "other/index.html"] {
            std::fs::write(tmp.join(f), "").unwrap();
        }
        let app = tmp.join("mono/app");
        symlink("../../other/sub", app.join("src")).unwrap();
        symlink("../ui", app.join("ui")).unwrap();
        symlink("../../other/index.html", app.join("page.html")).unwrap();
        symlink("nowhere", app.join("gone.html")).unwrap();
        symlink("web/deep/deeper", app.join("in")).unwrap();
        std::fs::create_dir_all(app.join(".impeccable/live")).unwrap();
        std::fs::write(app.join(".impeccable/live/server.json"), "").unwrap();
        symlink(".impeccable/live", app.join("pub")).unwrap();
        symlink("web", app.join("node_modules")).unwrap();
        symlink(".impeccable/live/server.json", app.join("state.html")).unwrap();
        let abs = |f: &str| tmp.join(f).to_str().unwrap().to_string();
        for (file, may) in [
            ("index.html", true),
            ("web/new/deep.html", true),
            ("ui/a.html", true),
            ("../ui/a.html", true),
            ("web/../index.html", true),
            (&abs("mono/app/index.html"), true),
            ("src/a.html", false),
            ("src/new.html", false),
            // As text it is the project's own page; the filesystem reads the other project's.
            ("src/../index.html", false),
            // The other way round.
            ("in/../../../other/index.html", false),
            // Beside the link's target there is no such file; the text is a link out of the project.
            ("in/../page.html", false),
            ("page.html", false),
            ("gone.html", false),
            ("../../other/index.html", false),
            ("../../new.html", false),
            (&abs("other/index.html"), false),
            ("../.git/hooks/pre-commit", false),
            // Not there yet.
            ("web/.git", false),
            ("web/.git/config", false),
            ("web/.GIT/HEAD", false),
            ("web/new/../.git/config", false),
            ("web/.github/new.yml", true),
            // The live state, by a link, a link to one of its files, and in the case of another filesystem.
            ("pub/server.json", false),
            ("pub/new.json", false),
            ("state.html", false),
            // By its own name, where that is the link.
            ("node_modules/x.html", false),
            (".impeccable/live/server.json", false),
            (".Impeccable/live/x.html", false),
            ("web/.impeccable./x.html", false),
            ("Node_Modules/a/x.html", false),
            // A share or a device, before anything asks the disk.
            ("\\\\host\\share\\x.html", false),
            ("//host/share/x.html", false),
            (&format!("/{}", abs("mono/app/index.html")), false),
        ] {
            assert_eq!(may_name(file, app.to_str().unwrap()), may, "{file}");
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
