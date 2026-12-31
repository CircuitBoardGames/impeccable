//! JS: live/roots.mjs (resolution half). Root resolution for a live session:
//! appRoot / repoRoot / contextRoot resolved once, persisted by the boot, and
//! re-entered by every helper through `enter_live_root`.

use crate::manifests::{in_repo, read_manifest_at, read_pointer_entries, RootsManifest};
use crate::server;
use crate::util::{
    exists, inside_or_equal, is_dir, jsp, kill0, read_dir_raw,
    rel_fwd, Env,
};
use impeccable_common::Io;
use impeccable_context::context::{first_existing, resolve_context, resolve_project_root};
use impeccable_context::target_args::TargetOptions;
use impeccable_context::util::homedir;

pub const PRODUCT_NAMES: [&str; 3] = ["PRODUCT.md", "Product.md", "product.md"];
pub const DESIGN_NAMES: [&str; 3] = ["DESIGN.md", "Design.md", "design.md"];
const CONTEXT_FALLBACK_DIRS: [&str; 2] = [".agents/context", "docs"];

pub const DEV_CONFIG_MARKERS: &[&str] = &[
    "vite.config.js",
    "vite.config.ts",
    "vite.config.mjs",
    "vite.config.mts",
    "vite.config.cjs",
    "svelte.config.js",
    "svelte.config.mjs",
    "svelte.config.ts",
    "next.config.js",
    "next.config.mjs",
    "next.config.ts",
    "astro.config.mjs",
    "astro.config.js",
    "astro.config.ts",
    "astro.config.cjs",
    "nuxt.config.ts",
    "nuxt.config.js",
    "nuxt.config.mjs",
    "remix.config.js",
    "react-router.config.ts",
    "angular.json",
    "webpack.config.js",
    "webpack.config.ts",
];

const CANDIDATE_SCAN_IGNORED: &[&str] = &[
    "node_modules",
    ".git",
    "dist",
    "build",
    "coverage",
    "vendor",
    "vendors",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".astro",
    ".turbo",
    ".cache",
    ".vercel",
];
const CANDIDATE_SCAN_DEPTH: usize = 2;

/// JS: hasDevConfig(dir)
pub fn has_dev_config(dir: &str) -> bool {
    if DEV_CONFIG_MARKERS
        .iter()
        .any(|name| exists(&jsp::join(&[dir, name])))
    {
        return true;
    }
    exists(&jsp::join(&[dir, "index.html"])) && exists(&jsp::join(&[dir, "package.json"]))
}

/// JS: isAppRoot(dir)
pub fn is_app_root(dir: &str) -> bool {
    has_dev_config(dir) || exists(&jsp::join(&[dir, ".impeccable", "live", "config.json"]))
}

/// JS: findContextFile(dir, names)
pub fn find_context_file(dir: &str, names: &[&str]) -> Option<String> {
    if let Some(direct) = first_existing(dir, names) {
        return Some(direct);
    }
    for rel in CONTEXT_FALLBACK_DIRS {
        if let Some(nested) = first_existing(&jsp::join(&[dir, rel]), names) {
            return Some(nested);
        }
    }
    None
}

/// JS: findGitRoot(startDir)
pub fn find_git_root(start_dir: &str, env: &Env) -> Option<String> {
    let mut dir = jsp::resolve(start_dir, &[]);
    let home = jsp::resolve(&homedir(env), &[]);
    loop {
        if dir == home {
            return None;
        }
        if exists(&jsp::join(&[&dir, ".git"])) {
            return Some(dir);
        }
        let parent = jsp::dirname(&dir);
        if parent == dir {
            return None;
        }
        dir = parent;
    }
}

/// JS: walkUp(startDir, upperBound, visit)
fn walk_up<T>(
    start_dir: &str,
    upper_bound: &str,
    env: &Env,
    mut visit: impl FnMut(&str) -> Option<T>,
) -> Option<T> {
    let mut dir = jsp::resolve(start_dir, &[]);
    let stop = jsp::resolve(upper_bound, &[]);
    let home = jsp::resolve(&homedir(env), &[]);
    loop {
        if dir == home {
            return None;
        }
        if let Some(hit) = visit(&dir) {
            return Some(hit);
        }
        if dir == stop {
            return None;
        }
        let parent = jsp::dirname(&dir);
        if parent == dir {
            return None;
        }
        dir = parent;
    }
}

/// JS: discoverAppCandidates(rootDir, depth)
pub fn discover_app_candidates(root_dir: &str, depth: usize) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    fn scan(dir: &str, remaining: usize, found: &mut Vec<String>) {
        let Some(entries) = read_dir_raw(dir) else {
            return;
        };
        for entry in entries {
            if !entry.is_dir {
                continue;
            }
            if entry.name.starts_with('.') || CANDIDATE_SCAN_IGNORED.contains(&entry.name.as_str())
            {
                continue;
            }
            let abs = jsp::join(&[dir, &entry.name]);
            if is_app_root(&abs) {
                found.push(abs);
                continue;
            }
            if remaining > 1 {
                scan(&abs, remaining - 1, found);
            }
        }
    }
    scan(&jsp::resolve(root_dir, &[]), depth, &mut found);
    found.sort();
    found
}

/// JS: `{ name, path }` selection candidates.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SelectionCandidate {
    pub name: String,
    pub path: String,
}

pub enum RootsResult {
    Manifest(RootsManifest),
    Selection(Vec<SelectionCandidate>),
}

/// JS: resolveRoots({ cwd, targetPath })
pub fn resolve_roots(cwd: &str, target_path: Option<&str>, env: &Env) -> RootsResult {
    let abs_cwd = jsp::resolve(cwd, &[]);
    let abs_target: Option<String> = target_path.map(|t| {
        if jsp::is_absolute(t) {
            t.to_string()
        } else {
            jsp::resolve(&abs_cwd, &[t])
        }
    });
    let target_dir = match &abs_target {
        Some(t) => {
            if is_dir(t) {
                t.clone()
            } else {
                jsp::dirname(t)
            }
        }
        None => abs_cwd.clone(),
    };

    let target_git_root = find_git_root(&target_dir, env);
    let cwd_git_root = if target_git_root.is_some() {
        None
    } else {
        find_git_root(&abs_cwd, env)
    };
    let repo_root: Option<String> = target_git_root.or_else(|| match cwd_git_root {
        Some(r) if inside_or_equal(&target_dir, &r) => Some(r),
        _ => None,
    });
    let upper_bound = repo_root.clone().unwrap_or_else(|| target_dir.clone());

    let legacy_root = resolve_project_root(
        &abs_cwd,
        &TargetOptions {
            target_path: abs_target.clone(),
        },
        env,
    );
    let marker_bound = if abs_target.is_some()
        && inside_or_equal(&target_dir, &legacy_root)
        && inside_or_equal(&legacy_root, &upper_bound)
    {
        legacy_root.clone()
    } else {
        upper_bound.clone()
    };

    let mut app_root = walk_up(&target_dir, &marker_bound, env, |dir| {
        if is_app_root(dir) {
            Some(dir.to_string())
        } else {
            None
        }
    });
    let mut resolved_from: Option<String> = app_root.as_ref().map(|_| match &abs_target {
        Some(t) => {
            let rel = jsp::relative("/", &abs_cwd, t);
            format!("target:{}", if rel.is_empty() { "." } else { &rel })
        }
        None => "cwd".to_string(),
    });

    if app_root.is_none() && abs_target.is_none() {
        let candidates = discover_app_candidates(&abs_cwd, CANDIDATE_SCAN_DEPTH);
        if candidates.len() == 1 {
            app_root = Some(candidates[0].clone());
            resolved_from = Some(format!(
                "candidate:{}",
                jsp::relative("/", &abs_cwd, &candidates[0])
            ));
        } else if candidates.len() > 1 {
            return RootsResult::Selection(
                candidates
                    .iter()
                    .map(|abs| SelectionCandidate {
                        name: jsp::basename(abs),
                        path: rel_fwd(&abs_cwd, abs),
                    })
                    .collect(),
            );
        }
    }

    let app_root = match app_root {
        Some(r) => r,
        None => {
            resolved_from = Some("fallback".to_string());
            if inside_or_equal(&target_dir, &legacy_root) {
                legacy_root.clone()
            } else {
                target_dir.clone()
            }
        }
    };

    let effective_repo_root = match &repo_root {
        Some(r) if inside_or_equal(&app_root, r) => r.clone(),
        _ => app_root.clone(),
    };

    let product_path = walk_up(&app_root, &effective_repo_root, env, |dir| {
        find_context_file(dir, &PRODUCT_NAMES)
    });
    let design_path = walk_up(&app_root, &effective_repo_root, env, |dir| {
        find_context_file(dir, &DESIGN_NAMES)
    });
    // #1022: the app/repo walk-up is live's own addition, and it never saw the
    // `IMPECCABLE_CONTEXT_DIR` fallback that `impeccable context` resolves, so a
    // project keeping its documents out of the app tree gated the boot on
    // context_missing. Pair-missing only, exactly like `resolve_context`.
    let (product_path, design_path) = if product_path.is_none() && design_path.is_none() {
        let resolved = resolve_context(
            &abs_cwd,
            &TargetOptions {
                target_path: abs_target.clone(),
            },
            env,
        );
        (resolved.product_path, resolved.design_path)
    } else {
        (product_path, design_path)
    };
    let context_root = product_path
        .as_deref()
        .map(jsp::dirname)
        .or_else(|| design_path.as_deref().map(jsp::dirname));

    RootsResult::Manifest(RootsManifest {
        version: crate::manifests::ROOTS_MANIFEST_VERSION,
        session_root: jsp::join(&[&app_root, ".impeccable", "live"]),
        app_root,
        repo_root: effective_repo_root,
        context_root,
        product_path,
        design_path,
        resolved_from,
    })
}

/// JS: hasLiveServer(appRoot). The identity probe (authenticated `/status`)
/// runs natively (see `server::probe_status`) instead of via `node -e`.
fn has_live_server(app_root: &str, env: &Env) -> bool {
    let Some(info) = crate::paths::own_server_info(app_root, env) else {
        return false;
    };
    let Some(pid) = info.get("pid").and_then(|p| p.as_i64()) else {
        return false;
    };
    if !matches!(info.get("pid"), Some(serde_json::Value::Number(_))) {
        return false;
    }
    let port = crate::util::js_number(info.get("port"));
    let token = info.get("token").and_then(|t| t.as_str());
    match kill0(pid) {
        Ok(()) => {}
        Err("EPERM") => {}
        Err(_) => return false,
    }
    match (port, token) {
        (Some(p), Some(t)) if p.fract() == 0.0 && p > 0.0 => {
            server::probe_status(p as u16, t, 1200)
        }
        _ => false,
    }
}

pub struct LiveRootsResolution {
    pub manifest: Option<RootsManifest>,
    pub selection: Option<Vec<SelectionCandidate>>,
    pub source: &'static str,
}

/// JS: resolveLiveRoots(cwd, { targetPath }). Writes the multi-app warning
/// to `io.stderr`.
pub fn resolve_live_roots(
    cwd: &str,
    target_path: Option<&str>,
    io: &mut Io,
) -> LiveRootsResolution {
    let abs_cwd = jsp::resolve(cwd, &[]);
    let env = io.env.clone();
    if target_path.is_none() {
        let bound = find_git_root(&abs_cwd, &env).unwrap_or_else(|| abs_cwd.clone());
        if let Some(persisted) = walk_up(&abs_cwd, &bound, &env, |dir| read_manifest_at(dir, &env)) {
            return LiveRootsResolution {
                manifest: Some(persisted),
                selection: None,
                source: "persisted",
            };
        }
        if let Some(git_root) = find_git_root(&abs_cwd, &env) {
            let candidates: Vec<RootsManifest> = read_pointer_entries(&git_root)
                .iter()
                // A checkout can commit the pointer too (impeccable#113). What is asked about is the path that is used:
                // `/repo/link/../app` and `repo/app` are others for the disk.
                .map(|e| jsp::resolve(&e.app_root, &[]))
                .filter(|app| in_repo(app, &git_root))
                .filter_map(|app| read_manifest_at(&app, &env))
                .collect();
            if !candidates.is_empty() {
                let live_apps: Vec<RootsManifest> = candidates
                    .iter()
                    .filter(|m| has_live_server(&m.app_root, &env))
                    .cloned()
                    .collect();
                let recovering: Vec<RootsManifest> = if !live_apps.is_empty() {
                    live_apps
                } else {
                    // An open session that this machine wrote. A checkout can commit a snapshot or a journal, and with it
                    // chose the app (impeccable#106).
                    let stores: Vec<_> = candidates
                        .iter()
                        .map(|m| crate::session::open_live_session_store(&m.app_root, &env, None))
                        .collect();
                    let open: Vec<RootsManifest> = std::iter::zip(&candidates, &stores)
                        .filter(|(_, store)| store.has_active_session())
                        .map(|(m, _)| m.clone())
                        .collect();
                    // The commands say what they cannot read in the app they use, which is the first one now.
                    for (m, store) in std::iter::zip(&candidates, &stores).skip(1) {
                        if open.is_empty() && !store.refused_sessions().is_empty() {
                            io.err(&format!(
                                "[impeccable live] {} has a session that this process cannot read, so it was not chosen for it. Run live-status from that directory to see why.\n",
                                crate::instructions::one_line(&m.app_root)
                            ));
                        }
                    }
                    open
                };
                let tier = if !recovering.is_empty() {
                    recovering
                } else {
                    candidates
                };
                if tier.len() > 1 {
                    let chosen = &tier[0].app_root;
                    let others: Vec<&str> = tier[1..].iter().map(|m| m.app_root.as_str()).collect();
                    io.err(&format!(
                        "[impeccable live] Multiple apps in this repo have live state; using {}. Other candidate(s): {}. Run from the app directory (or pass --target) to address a specific app.\n",
                        chosen,
                        others.join(", ")
                    ));
                }
                return LiveRootsResolution {
                    manifest: Some(tier[0].clone()),
                    selection: None,
                    source: "pointer",
                };
            }
        }
    }
    match resolve_roots(&abs_cwd, target_path, &env) {
        RootsResult::Selection(c) => LiveRootsResolution {
            manifest: None,
            selection: Some(c),
            source: "fresh",
        },
        RootsResult::Manifest(m) => LiveRootsResolution {
            manifest: Some(m),
            selection: None,
            source: "fresh",
        },
    }
}

pub const TARGET_ARG_ERROR: &str =
    "--target requires a path value (use --target <path> or --target=<path>)";

/// JS: consumeTargetArg(argv). Removes the pair from `argv`.
pub fn consume_target_arg(argv: &mut Vec<String>) -> Result<Option<String>, String> {
    let mut i = 0;
    while i < argv.len() {
        let arg = argv[i].clone();
        if arg == "--target" {
            let value = argv.get(i + 1).cloned();
            match value {
                Some(v) if !v.is_empty() && !v.starts_with("--") => {
                    argv.drain(i..i + 2);
                    return Ok(Some(v));
                }
                _ => return Err(TARGET_ARG_ERROR.to_string()),
            }
        }
        if let Some(v) = arg.strip_prefix("--target=") {
            if v.is_empty() {
                return Err(TARGET_ARG_ERROR.to_string());
            }
            let v = v.to_string();
            argv.remove(i);
            return Ok(Some(v));
        }
        i += 1;
    }
    Ok(None)
}

/// JS: enterLiveRoot(cwd). Consumes `--target` from `args`, resolves the
/// governing roots, and moves `io.cwd` onto the appRoot. `Err(code)` means
/// the process must exit with that code (the message is already on stderr);
/// `Ok(None)` is the selection-ambiguity case (stay put).
pub fn enter_live_root(args: &mut Vec<String>, io: &mut Io) -> Result<Option<RootsManifest>, i32> {
    let target = match consume_target_arg(args) {
        Ok(t) => t,
        Err(msg) => {
            io.err(&format!("[impeccable live] {}\n", msg));
            return Err(1);
        }
    };
    let cwd = io.cwd.to_string_lossy().into_owned();
    let resolved = resolve_live_roots(&cwd, target.as_deref(), io);
    let Some(manifest) = resolved.manifest else {
        refuse_linked_state(io)?;
        return Ok(None);
    };
    let app_root = manifest.app_root.clone();
    if jsp::resolve(&cwd, &[]) != jsp::resolve(&app_root, &[]) {
        if !is_dir(&app_root) {
            io.err(&format!(
                "[impeccable live] resolved app root does not exist: {} (stale roots manifest? re-run the live boot, or pass --target <path>)\n",
                app_root
            ));
            return Err(1);
        }
        io.cwd = std::path::PathBuf::from(&app_root);
    }
    refuse_linked_state(io)?;
    Ok(Some(manifest))
}

/// impeccable#116: a folder that live mode keeps its own files in, and that is a link or no folder, as a path from `root`: the
/// first one down, so that nobody who is told of it takes a real folder behind the link for the link. A checkout can commit one,
/// and what live mode writes and clears there is then outside the project. One that stays in the project is refused too, as in
/// `session_root_inside`. The folders that are not in this list are asked for where they are used.
pub fn linked_state_folder(root: &str) -> Option<String> {
    ["", "/live", "/live/annotations", "/live/accept-receipts", "/live/locks"]
        .into_iter()
        .map(|sub| format!(".impeccable{sub}"))
        .find(|rel| !crate::svelte_component::session_root_inside(root, rel))
}

pub const LINKED_STATE_HINT: &str = "Live mode keeps its own files there and follows no link. Ask the user whether it is theirs. If it is a link and is to go, remove only the link, never what it leads to. If a live server was started here before, it may still run: end its process, and take what it put into the page out again.";

/// The first such folder of the state that a command run in `cwd` uses: that of `cwd`, or of its project where that is another.
/// What a server does later asks again: a checkout can put a link there while it runs.
pub fn linked_state(cwd: &str, env: &Env) -> Option<String> {
    let project = jsp::dirname(&crate::paths::impeccable_dir(cwd, env));
    let at = |root: &str| linked_state_folder(root).map(|rel| jsp::join(&[root, &rel]));
    at(cwd).or_else(|| at(&project))
}

/// The check above for a command that is about to use the state of `io.cwd`. `Err(1)` if it must stop.
pub fn refuse_linked_state(io: &mut Io) -> Result<(), i32> {
    let Some(at) = linked_state(&io.cwd.to_string_lossy(), &io.env) else {
        return Ok(());
    };
    io.err(&format!("[impeccable live] {at} is a link or not a folder. {LINKED_STATE_HINT}\n"));
    Err(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(path: &str, body: &str) {
        std::fs::create_dir_all(jsp::dirname(path)).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn fixture(tag: &str) -> (String, Env) {
        let base = std::env::temp_dir().join(format!(
            "impeccable-live-roots-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let env: Env = [("HOME".to_string(), "/nonexistent-home".to_string())]
            .into_iter()
            .collect();
        (base.to_string_lossy().into_owned(), env)
    }

    /// A dev-server app root with no context document anywhere in it or above.
    fn bare_app(tmp: &str) -> String {
        let app = jsp::join(&[tmp, "app"]);
        write_file(
            &jsp::join(&[&app, "index.html"]),
            "<!doctype html><title>app</title>\n",
        );
        write_file(
            &jsp::join(&[&app, "package.json"]),
            "{ \"name\": \"app\" }\n",
        );
        app
    }

    // #1022: live resolves PRODUCT.md / DESIGN.md through the same resolver as
    // `impeccable context`, so an out-of-tree IMPECCABLE_CONTEXT_DIR is honored
    // instead of the boot gating on context_missing.
    #[test]
    fn resolve_roots_honors_the_context_env_dir() {
        let (tmp, mut env) = fixture("env-dir");
        let app = bare_app(&tmp);
        let ctx = jsp::join(&[&tmp, "governance", "context"]);
        write_file(&jsp::join(&[&ctx, "PRODUCT.md"]), "# Product\n");
        write_file(&jsp::join(&[&ctx, "DESIGN.md"]), "# Design\n");
        env.insert("IMPECCABLE_CONTEXT_DIR".to_string(), ctx.clone());

        let RootsResult::Manifest(manifest) = resolve_roots(&app, None, &env) else {
            panic!("expected a roots manifest");
        };
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(
            manifest.product_path.as_deref(),
            Some(jsp::join(&[&ctx, "PRODUCT.md"]).as_str())
        );
        assert_eq!(
            manifest.design_path.as_deref(),
            Some(jsp::join(&[&ctx, "DESIGN.md"]).as_str())
        );
        assert_eq!(manifest.context_root.as_deref(), Some(ctx.as_str()));
    }

    // The env dir is a fallback for the pair, exactly as in `impeccable context`:
    // a document found by the app walk-up keeps its own path.
    #[test]
    fn env_dir_does_not_override_a_walked_up_product() {
        let (tmp, mut env) = fixture("env-no-override");
        let app = bare_app(&tmp);
        write_file(&jsp::join(&[&app, "PRODUCT.md"]), "# Product in app\n");
        let ctx = jsp::join(&[&tmp, "elsewhere"]);
        write_file(&jsp::join(&[&ctx, "PRODUCT.md"]), "# Should not load\n");
        write_file(&jsp::join(&[&ctx, "DESIGN.md"]), "# Design elsewhere\n");
        env.insert("IMPECCABLE_CONTEXT_DIR".to_string(), ctx.clone());

        let RootsResult::Manifest(manifest) = resolve_roots(&app, None, &env) else {
            panic!("expected a roots manifest");
        };
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(
            manifest.product_path.as_deref(),
            Some(jsp::join(&[&app, "PRODUCT.md"]).as_str())
        );
        assert_eq!(manifest.design_path, None);
    }
}
