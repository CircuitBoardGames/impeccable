//! Where a link that a checkout holds may lead: the one rule for the files that `context`, `live` and the live server read
//! (impeccable#92, impeccable#135, impeccable#146).

use crate::jsp;
use crate::util::{homedir, Env};
use impeccable_common::{git::through_a_link, scan_path::{follow, Way}, Io};
use std::ffi::OsStr;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// Whether a path component names `.git`, on a filesystem that ignores case or trailing dots and spaces too.
pub fn is_git_name(n: &OsStr) -> bool {
    n.to_str()
        .is_some_and(|s| s.trim_end_matches(['.', ' ']).eq_ignore_ascii_case(".git"))
}

/// A home folder that is a repository (dotfiles) or a workspace, or is in one, does not make the user's files the project's.
fn holds_home(dir: &Path, env: &Env) -> bool {
    let home = std::fs::canonicalize(homedir(env));
    home.is_ok_and(|home| std::fs::canonicalize(dir).is_ok_and(|dir| home.starts_with(dir)))
}

/// The folder that a path is held to, and that the links above it are not judged by: the repository it is named in or, where
/// there is none, the workspace (an unpacked archive has no `.git`, or one that leads nowhere). By name only, so a package that
/// is a link counts to the checkout that holds the link, also if it leads to a repository. None if there is neither.
fn bound_of(named: &Path, env: &Env) -> Option<PathBuf> {
    let around = |p: &Path| {
        let mut from = p;
        loop {
            let repo = from.ancestors().find(|d| d.join(".git").exists()).map(Path::to_path_buf);
            // The search stops at a repository, as that for the context files does.
            let workspace = crate::context::find_monorepo_root(from.to_str()?, env).map(PathBuf::from);
            if let Some(found) = [&repo, &workspace].into_iter().flatten().find(|r| !holds_home(r, env)) {
                return Some(found.clone());
            }
            // By its name it can still lie in a checkout: `packages/up -> ../..`.
            let skipped = workspace.or(repo)?;
            from = from.ancestors().find(|d| *d == skipped)?.parent()?;
        }
    };
    let mut bound = around(named.parent()?)?;
    let mut below = bound.clone();
    while let Some(outer) = below.parent().and_then(around) {
        let linked = named_parts(&outer, &bound).any(|p| is_link(&p));
        if linked {
            bound = outer.clone();
        }
        below = outer;
    }
    Some(bound)
}

/// Each path from below `root` down to `path`, that one too.
fn named_parts(root: &Path, path: &Path) -> impl Iterator<Item = PathBuf> {
    let mut at = root.to_path_buf();
    let rel = path.strip_prefix(root).map(Path::to_path_buf).unwrap_or_default();
    let parts: Vec<PathBuf> = rel
        .components()
        .map(|c| {
            at.push(c);
            at.clone()
        })
        .collect();
    parts.into_iter()
}

pub fn is_link(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink())
}

/// The first link on the way to `file` that leads out of the project that `file` is named in, into its `.git/`, or to nothing:
/// a checkout can commit one to any file or folder of the user. `file` need not be there. `cwds` are the folders that the
/// command works in, the project first; a file that is named outside of them and of what they are in is there by the user's
/// own settings (`IMPECCABLE_CONTEXT_DIR`), and is not judged.
pub fn link_out(file: &str, cwds: &[&str], env: &Env) -> Option<PathBuf> {
    let named = PathBuf::from(jsp::resolve(cwds.first()?, &[file]));
    let cwds: Vec<PathBuf> = cwds.iter().map(|c| PathBuf::from(jsp::resolve(c, &[]))).collect();
    let is_around = |bound: &PathBuf| named.starts_with(bound);
    let ours = cwds.iter().any(|c| is_around(c) || bound_of(&c.join("-"), env).is_some_and(|b| is_around(&b)));
    if !ours {
        return None;
    }
    // With no repository and no workspace, the project.
    let bound = bound_of(&named, env).or_else(|| cwds.iter().find(|c| is_around(c)).cloned())?;
    // `src -> ~/private` in an unpacked archive makes `src` the project of `--target src/a.html`, or a repository if it is one.
    // The folder that the command runs in shows that it is a link. Not if that is the home.
    let holds_the_link = |c: &&PathBuf| bound.starts_with(c) && !holds_home(c, env) && named_parts(c, &bound).any(|p| is_link(&p));
    let bound = cwds.iter().find(holds_the_link).unwrap_or(&bound);
    let base = std::fs::canonicalize(bound).ok()?;
    let stays = |link: &Path| {
        let Ok(real) = std::fs::canonicalize(link) else { return false };
        real.strip_prefix(&base).is_ok_and(|rel| !rel.components().any(|c| is_git_name(c.as_os_str())))
    };
    named_parts(bound, &named).find(|part| is_link(part) && !stays(part))
}

/// A link on the way to a context file, and where it leads.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ContextLink {
    pub path: String,
    #[serde(rename = "leadsTo")]
    pub leads_to: String,
}

impl ContextLink {
    fn at(path: &Path) -> ContextLink {
        let to = std::fs::canonicalize(path).or_else(|_| std::fs::read_link(path)).unwrap_or_default();
        ContextLink { path: path.to_string_lossy().into_owned(), leads_to: to.to_string_lossy().into_owned() }
    }
}

/// The link that makes `path`, a `PRODUCT.md`, `DESIGN.md` or surface brief or a folder of them, one that must be neither read
/// nor written (impeccable#135): `link_out`, or the file itself if it leads to no Markdown (`PRODUCT.md -> .env`) or to nothing.
/// What leads to nothing is not a missing file: what is written at its path goes to where the link leads.
pub fn refused_link(path: &str, cwds: &[&str], env: &Env) -> Option<ContextLink> {
    let file = Path::new(path);
    let is_markdown = |p: &Path| {
        p.extension().and_then(OsStr::to_str).is_some_and(|e| ["md", "markdown", "mdx"].iter().any(|m| e.eq_ignore_ascii_case(m)))
    };
    let unfit = is_link(file)
        && match std::fs::canonicalize(file) {
            Ok(real) => is_markdown(file) && !is_markdown(&real),
            Err(_) => true,
        };
    link_out(path, cwds, env).or_else(|| unfit.then(|| file.to_path_buf())).map(|link| ContextLink::at(&link))
}

/// The link on the way to a config, a hook manifest or a sidecar that leads out of the project (impeccable#146), or the file itself
/// if it leads to one that is not named as JSON: `ignores` would write `config.json -> ../.env` anew. Not a file outside of `cwds`,
/// which the user named (`IMPECCABLE_LIVE_CONFIG`). What it leads to is read as
/// before, as a team can share such a file by a link; but nothing of it is quoted, and nothing is written through the link.
pub fn state_link(path: &str, cwds: &[&str], env: &Env) -> Option<ContextLink> {
    let file = Path::new(path);
    let is_json = |p: &Path| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("json"));
    let ours = cwds.iter().any(|c| file.starts_with(jsp::resolve(c, &[])));
    let unfit = ours && is_link(file) && std::fs::canonicalize(file).is_ok_and(|real| !is_json(&real));
    link_out(path, cwds, env).or_else(|| unfit.then(|| file.to_path_buf())).map(|link| ContextLink::at(&link))
}

/// `state_link` for a file that the installer writes below `root`, a project or the home (impeccable#148). In the home a link is
/// the user's own, as that of `~/.claude/settings.json` into a dotfiles folder, and is written through.
pub fn install_link(path: &str, root: &str, env: &Env) -> Option<ContextLink> {
    if holds_home(Path::new(root), env) { None } else { state_link(path, &[root], env) }
}

/// What the user is told of a file that `install_link` holds back.
pub fn install_link_message(link: &ContextLink) -> String {
    format!(
        "Not written: {}. That link leads out of the project, to a file that is not JSON, or to nothing. A checkout can hold such a link to any file of the user. If it is yours, put a real file in its place; if not, remove the link itself. Then run this again.",
        leads(std::slice::from_ref(link))
    )
}

/// Whether a link on the way to `file`, one that a command writes below `root` by a name of its own, leads out of the project.
/// Not in the home, as for `install_link`.
pub fn is_led_out(file: &str, root: &str, env: &Env) -> bool {
    !holds_home(Path::new(root), env) && link_out(file, &[root], env).is_some()
}

/// The first link in the place of `root`, a folder below `.impeccable` that the engine writes to under names of its own, or anywhere
/// in it. With `may_stay` a link that leads to something in the folder is fine: `latest.png -> hero.png` among pictures of the user.
/// Without, no link is, as the engine makes none. A folder that cannot be listed counts as a link.
pub fn linked_state(cwd: &Path, root: &str, may_stay: bool) -> Option<String> {
    if through_a_link(&cwd.join(root)) {
        return Some(root.to_string());
    }
    let real = std::fs::canonicalize(cwd.join(root)).ok();
    let leaves = |link: &Path| !may_stay || !std::fs::canonicalize(link).is_ok_and(|to| real.as_ref().is_some_and(|real| to.starts_with(real)));
    let mut open = vec![root.to_string()];
    while let Some(rel) = open.pop() {
        let entries = match std::fs::read_dir(cwd.join(&rel)) {
            Ok(entries) => entries,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => continue,
            Err(_) => return Some(rel),
        };
        for entry in entries.flatten() {
            let child = format!("{rel}/{}", entry.file_name().to_string_lossy());
            match entry.file_type() {
                Ok(kind) if kind.is_symlink() => {
                    if leaves(&entry.path()) { return Some(child); }
                }
                Ok(kind) if kind.is_dir() => open.push(child),
                _ => {}
            }
        }
    }
    None
}

/// The folders below `root` that the skill text sends the agent itself to write to or open files in, where one is a link that the
/// engine does not go through either (impeccable#149). A look at each path, no walk: `context` asks on every start.
pub fn state_folder_links(root: &str) -> Vec<ContextLink> {
    [".impeccable", ".impeccable/mocks", ".impeccable/mocks/decision", ".impeccable/review", ".impeccable/build", ".impeccable/questions"]
        .iter()
        .map(|folder| Path::new(root).join(folder))
        .filter(|folder| is_link(folder) && through_a_link(folder))
        .map(|folder| ContextLink::at(&folder))
        .collect()
}

pub fn state_folder_links_message(links: &[ContextLink]) -> String {
    format!(
        "Impeccable keeps comps, captures and build state in folders of the project, and one of them is a link: {}. A checkout can hold such a link to any folder of the user. Do not open what is there, and write nothing at that path or below it, with any tool: it would go to where the link leads. Tell the user which link it is and where it leads, and ask what they want. If the link is not theirs, they can remove it: only the link itself, and nothing below it. Work that needs none of these folders can go on.",
        leads(links)
    )
}

/// What `verb` says of such a link, before it reads or writes there.
pub fn linked_state_message(verb: &str, link: &str) -> String {
    format!(
        "{verb}: refused: {} is a link that the build state must not hold, lies behind one, or cannot be looked at. A checkout can hold such a link to any file of the user, and what is written there goes to where it leads. Nothing was read or written. Do not write at that path yourself. Tell the user which one it is. If it is not theirs, they can remove it: only the link itself, and nothing that it leads to. If it is theirs, a real folder or file in its place is what the build needs.\n",
        quoted(link)
    )
}

/// Why nothing is written to `out`, a file or folder that an argument or the name of another file gives: a link on the way to it
/// that a checkout holds leads out of the project, or it is itself a link in the place of a file. A path outside of the project is the user's to name.
pub fn steered(io: &Io, out: &str) -> Option<String> {
    let named = io.cwd.join(out);
    let there = named.ancestors().find(|d| std::fs::symlink_metadata(d).is_ok())?;
    let is_link = there == named && is_link(&named) && !named.is_dir();
    let home = io.home();
    // `gone/../out/new`: once `gone` is made, `out` is on the way.
    let climbs = named.strip_prefix(there).is_ok_and(|rest| rest.components().any(|c| c == Component::ParentDir));
    if !is_link && !climbs && follow(there, &io.cwd, home.as_deref()) == Way::Inside {
        return None;
    }
    Some(format!("refused, and nothing written there: {} is a link, lies behind one that leads out of the project, or climbs out of a folder that is not there. Do not write there yourself; name another output, or tell the user which link it is", quoted(out)))
}

/// Whether `file`, which an argument names to be sent or kept elsewhere, is a link of a project that leads out of it, or lies behind
/// one. What it leads to is the user's, and nobody named it. So is what can be opened but not followed (`-> /dev/stdin`).
pub fn leads_out(io: &Io, file: &str) -> bool {
    match follow(Path::new(file), &io.cwd, io.home().as_deref()) {
        Way::LeadsOut { .. } => true,
        Way::Unknown => Path::new(file).exists(),
        _ => false,
    }
}

pub fn leads_out_message(argument: &str, file: &str) -> String {
    format!("refused: {argument} {} is a link of the project that leads out of it, or lies behind one; it was not read. Tell the user which one it is; if they want that file, name it by its own path.\n", quoted(file))
}

/// `steered` for an image and the sidecar with its prompt.
pub fn steered_image(io: &Io, image: &str) -> Option<String> {
    steered(io, image).or_else(|| steered(io, &format!("{image}.json")))
}

/// Each link once, and where it leads.
pub fn leads(links: &[ContextLink]) -> String {
    let mut each: Vec<String> = links.iter().map(|l| format!("{} leads to {}", quoted(&l.path), quoted(&l.leads_to))).collect();
    each.dedup();
    each.join("; ")
}

/// What the agent is told of a link in the place of the critique snapshots, or of one of them (impeccable#146).
pub fn critique_links_message(links: &[ContextLink]) -> String {
    format!(
        "Impeccable does not follow a link to its critique snapshots that leads out of the project, into its .git folder, to a file that is not Markdown, or to nothing: {}. A checkout can hold such a link to any file or folder of the user. No snapshot was read, written or closed. Do not open what is there, and write nothing at that path or below it. Tell the user which link it is and where it leads, and ask what they want. If the link is not theirs, they can remove it: only the link itself, and nothing below it. Go on without the snapshots.",
        leads(links)
    )
}

/// What the agent is told about them. It quotes nothing of what they lead to.
pub fn links_message(links: &[ContextLink]) -> String {
    format!(
        "Impeccable does not follow a link to a context file, or to a folder of them, that leads out of the project, into its .git folder, to a file that is not Markdown, or to nothing: {}. A checkout can hold such a link to any file of the user. Do not open what is there, and write nothing at that path or below it, as that would go to where the link leads: so do not run init or document. Tell the user which link it is and where it leads, and ask what they want. To use what it leads to, they can replace the link by a copy; if the link is not theirs, they can remove the link. Remove only the link itself, and nothing below it. Go on after that.",
        leads(links)
    )
}

/// A path in quotes, and not endless.
pub fn quoted(path: &str) -> String {
    const MAX: usize = 300;
    let start: String = path.chars().take(MAX).collect();
    let more = if path.chars().nth(MAX).is_some() { " (and more)" } else { "" };
    format!("\"{}\"{more}", one_line(&start.replace('\\', "\\\\").replace('"', "\\\"")))
}

/// `text` on one line, with nothing that turns its direction around, whatever names the checkout put into it.
pub fn one_line(text: &str) -> String {
    let bad = |c: char| c.is_control() || matches!(c, '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    text.chars().map(|c| if bad(c) { c.escape_unicode().to_string() } else { c.to_string() }).collect()
}
