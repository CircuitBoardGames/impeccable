//! Where a link that a checkout holds may lead: the one rule for the files that `context`, `live` and the live server read
//! (impeccable#92, impeccable#135, impeccable#146).

use crate::jsp;
use crate::util::{homedir, Env};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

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
