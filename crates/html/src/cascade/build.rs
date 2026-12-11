//! The DOM half of `css-cascade.mjs`: `collectStaticCssText`,
//! `buildStaticStyleMap` (rule matching, inline styles, the pseudo-element
//! accent-dash / surface marking, the computed-style pass and the hover
//! pass). Everything here writes into a [`StaticDocument`].
//!
//! `buildBorderOverrideMap` / `buildCustomPropMap` are not ported: they read
//! the jsdom CSSOM (`document.styleSheets`, `rule.style.borderLeft`) which
//! the static document never had, so in the static path they were dead
//! (`customPropMap` is `null`, `overrides` is `null`).

use super::checks_shim::CustomProps;
use super::{
    apply_static_declaration, collect_static_css_rules, compare_static_priority,
    is_static_inherited_prop, make_default_style, normalize_static_css_value,
    parse_static_style_attribute, static_default_style, CssRule, DeclMeta, SpecifiedDecl,
    SpecifiedStore, StyleValues, STATIC_DEFAULT_STYLE,
};
use crate::dom::StaticDocument;
use crate::profile::{self, Meta, ProfileSink};
use ego_tree::NodeId;
use impeccable_core::checks::css_scan::{collect_css_custom_props, css_length_to_px};
use impeccable_core::checks::measures;
use impeccable_core::color::parse_any_color;
use impeccable_common::jsp;
use impeccable_core::js;
use indexmap::IndexMap;
use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

static STYLESHEET_REL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)(?-u:\b)stylesheet(?-u:\b)").expect("STYLESHEET_REL_RE"));
static REMOTE_HREF_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^(https?:)?//").expect("REMOTE_HREF_RE"));

/// JS: css-cascade.mjs#resolveLinkedCssPath(fileDir, href)
/// Cache-busting (styles.css?v=3) and root-relative (/static/app.css) hrefs
/// must not resolve as OS-absolute paths; otherwise the whole stylesheet is
/// invisible to every element-level check.
/// `boundary` (impeccable#38) is the directory the root-relative search must not climb above, so the search can
/// never find, and the warning never name, a file outside the project.
fn resolve_linked_css_path(file_dir: &str, href: &str, boundary: &str) -> String {
    let stripped = href.split(['?', '#']).next().unwrap_or("");
    let root_relative = stripped.starts_with('/') && !stripped.starts_with("//");
    if !root_relative {
        return jsp::resolve("/", &[file_dir, stripped]);
    }
    // Drop "." and reject ".." so /../outside.css cannot walk out of dir.
    let trimmed = stripped.trim_start_matches('/');
    let segments: Vec<&str> = trimmed
        .split(['/', '\\'])
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if segments.contains(&"..") {
        let joined = segments
            .iter()
            .filter(|p| **p != "..")
            .copied()
            .collect::<Vec<_>>()
            .join(jsp::SEP);
        return jsp::join(&[file_dir, &joined]);
    }
    let rel = segments.join(jsp::SEP);
    let mut dir = file_dir.to_string();
    loop {
        let parent = jsp::dirname(&dir);
        if parent == dir {
            break; // never use the filesystem root as document root
        }
        let candidate = jsp::join(&[&dir, &rel]);
        if std::fs::metadata(&candidate)
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return candidate;
        }
        // Stop at the project root so a coincidental ~/static/app.css cannot win.
        if dir == boundary
            || Path::new(&jsp::join(&[&dir, "package.json"])).exists()
            || Path::new(&jsp::join(&[&dir, ".git"])).exists()
        {
            break;
        }
        dir = parent;
    }
    jsp::join(&[file_dir, &rel])
}

/// The most a linked stylesheet may be. The JS reads any size; a scanned page can link `/dev/zero`, a FIFO or a
/// multi-gigabyte file, and reading that whole aborts or hangs the detector (impeccable#39). Real stylesheets,
/// minified framework bundles included, are well under this.
const MAX_LINKED_STYLESHEET_BYTES: u64 = 8 * 1024 * 1024;

/// The project root a linked stylesheet must stay inside (impeccable#38), for an already-canonical `dir`: the
/// HIGHEST ancestor holding `.git` (the repository, so a monorepo page can link a sibling package), else the nearest
/// holding `package.json`, else `dir` itself. The walk never reaches `$HOME` or `/`: a downloaded site with no marker
/// of its own must not inherit a dotfiles repo at `~/.git` or a stray `/package.json`, which would make the whole home
/// directory or disk readable.
fn linked_stylesheet_boundary(dir: &Path) -> std::path::PathBuf {
    let home = std::env::var_os("HOME").and_then(|h| std::fs::canonicalize(h).ok());
    let mut highest_git: Option<&Path> = None;
    let mut nearest_package: Option<&Path> = None;
    for ancestor in dir.ancestors() {
        if ancestor.parent().is_none() || Some(ancestor) == home.as_deref() {
            break;
        }
        if ancestor.join(".git").exists() {
            highest_git = Some(ancestor);
        }
        if nearest_package.is_none() && ancestor.join("package.json").exists() {
            nearest_package = Some(ancestor);
        }
    }
    highest_git.or(nearest_package).unwrap_or(dir).to_path_buf()
}

/// Why a linked stylesheet was not read.
enum LinkedStylesheetRefusal {
    /// Missing, unreadable, not a regular file, or outside the project. One case on purpose: the warning must
    /// not tell a scanned page which paths outside its project exist (impeccable#38).
    Unreadable,
    TooLarge,
}

/// Read a linked stylesheet only if it resolves, symlinks followed, inside the project root, is a regular file,
/// and is at most MAX_LINKED_STYLESHEET_BYTES. JS-PARITY: the JS reads any path the href resolves to, at any size.
fn read_linked_stylesheet(
    boundary: &Path,
    css_path: &str,
) -> Result<Vec<u8>, LinkedStylesheetRefusal> {
    use std::io::Read;
    let target =
        std::fs::canonicalize(css_path).map_err(|_| LinkedStylesheetRefusal::Unreadable)?;
    if !target.starts_with(boundary) {
        return Err(LinkedStylesheetRefusal::Unreadable);
    }
    // Checked BEFORE opening: opening a FIFO for reading blocks until a writer appears.
    let meta = std::fs::metadata(&target).map_err(|_| LinkedStylesheetRefusal::Unreadable)?;
    if !meta.is_file() {
        return Err(LinkedStylesheetRefusal::Unreadable);
    }
    if meta.len() > MAX_LINKED_STYLESHEET_BYTES {
        return Err(LinkedStylesheetRefusal::TooLarge);
    }
    // Bounded even if the file grows between the stat and the read.
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    std::fs::File::open(&target)
        .and_then(|f| {
            f.take(MAX_LINKED_STYLESHEET_BYTES + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|_| LinkedStylesheetRefusal::Unreadable)?;
    if bytes.len() as u64 > MAX_LINKED_STYLESHEET_BYTES {
        return Err(LinkedStylesheetRefusal::TooLarge);
    }
    Ok(bytes)
}

/// JS: css-cascade.mjs#collectStaticCssText(root, fileDir, profile, filePath, modules)
/// The text of every `<style>` element plus every local `<link rel=stylesheet>`
/// resolved relative to `file_dir` (query/hash stripped), joined with `\n`.
/// `warn` receives the JS `process.stderr.write` notice for an unreadable
/// linked stylesheet (once per resolved path per scan).
pub fn collect_static_css_text(
    doc: &StaticDocument,
    file_dir: &Path,
    profile: Option<&dyn ProfileSink>,
    file_path: &str,
    warn: Option<&dyn Fn(&str)>,
) -> String {
    let mut style_texts: Vec<String> = Vec::new();
    let mut warned_missing_stylesheets: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for style_el in doc.query_selector_all("style") {
        style_texts.push(style_el.text_content());
    }
    // Canonical first: a `..` in file_dir (a hook or library caller passes it through) must not make the boundary
    // walk land on a directory that is not an ancestor of the page (review of impeccable#38).
    let file_dir = std::fs::canonicalize(file_dir).unwrap_or_else(|_| file_dir.to_path_buf());
    let file_dir_str = file_dir.to_string_lossy().into_owned();
    let boundary = linked_stylesheet_boundary(&file_dir);
    let boundary_str = boundary.to_string_lossy().into_owned();
    for link in doc.query_selector_all("link") {
        let rel = link.get_attribute("rel").unwrap_or("");
        let href = link.get_attribute("href").unwrap_or("");
        if !STYLESHEET_REL_RE.is_match(rel) || href.is_empty() || REMOTE_HREF_RE.is_match(href) {
            continue;
        }
        let css_path = resolve_linked_css_path(&file_dir_str, href, &boundary_str);
        let read = profile::step(
            profile,
            Meta::new("preprocess", "inline-linked-stylesheet", file_path).with_detail(href),
            || read_linked_stylesheet(&boundary, &css_path),
        );
        match read {
            Ok(bytes) => style_texts.push(String::from_utf8_lossy(&bytes).into_owned()),
            Err(LinkedStylesheetRefusal::TooLarge) => {
                if warned_missing_stylesheets.insert(css_path.clone()) {
                    if let Some(warn) = warn {
                        warn(&format!(
                            "impeccable detect: linked stylesheet {href} is larger than {MAX_LINKED_STYLESHEET_BYTES} bytes and was skipped; color and custom-property rules will be incomplete\n"
                        ));
                    }
                }
            }
            Err(LinkedStylesheetRefusal::Unreadable) => {
                if warned_missing_stylesheets.insert(css_path.clone()) {
                    if let Some(warn) = warn {
                        warn(&format!(
                            "impeccable detect: could not read linked stylesheet {href} (resolved to {css_path}); color and custom-property rules will be incomplete\n"
                        ));
                    }
                }
            }
        }
    }
    style_texts.join("\n")
}

static PSEUDO_RULE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(&format!(
        r"(?i)^(.+?){ws}*::?(?:before|after)$",
        ws = js::WS
    ))
    .expect("PSEUDO_RULE_RE")
});
static PLACEHOLDER_RULE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)^(.*)(?:::placeholder|::?-webkit-input-placeholder|::?-moz-placeholder)$")
        .expect("PLACEHOLDER_RULE_RE")
});

fn placeholder_host_selector(selector: &str) -> Option<String> {
    let pm = PLACEHOLDER_RULE_RE.captures(selector)?;
    let captured = pm.get(1).map(|m| m.as_str()).unwrap_or("");
    let trimmed_end = captured.trim_end_matches(|c: char| js::is_js_whitespace(c));
    if trimmed_end.is_empty() {
        return Some("*".to_string());
    }
    // Only fill a trailing empty compound. `star_empty_compounds` would
    // rewrite `.label + ::placeholder` to `.label *+*`.
    let last = trimmed_end.chars().last().unwrap();
    if captured.len() != trimmed_end.len() || last == '>' || last == '+' || last == '~' {
        if last == '>' || last == '+' || last == '~' {
            Some(format!("{}*", trimmed_end))
        } else {
            Some(format!("{} *", trimmed_end))
        }
    } else {
        Some(trimmed_end.to_string())
    }
}
static COLOR_TOKEN_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(?:rgba?|hsla?|oklch|oklab|lab|lch|hwb|color-mix)\([^)]*(?:\([^)]*\))?[^)]*\)|#[0-9a-f]{3,8}(?-u:\b)")
        .expect("COLOR_TOKEN_RE")
});
static ZERO_LEN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^0(?:px)?$").expect("ZERO_LEN_RE"));
static WS_SPLIT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!("{}+", js::WS)).expect("WS_SPLIT_RE"));
static GRADIENT_RE: Lazy<Regex> = Lazy::new(|| Regex::new("(?i)gradient").expect("GRADIENT_RE"));

fn resolve_root(raw: &str, root: &impeccable_core::checks::css_scan::CustomProps) -> String {
    let lookup = |name: &str| root.get(name).cloned();
    measures::resolve_var_refs(raw, &lookup, 0)
}

/// The `::before` / `::after` rule pre-pass: mark base-selector matches whose
/// pseudo paints a short chromatic dash (`setAccentDashPseudo`) or a
/// full-cover opaque surface (`setPseudoSurface`).
fn mark_pseudo_rule(
    doc: &mut StaticDocument,
    rule: &CssRule,
    base_selector: &str,
    root_custom_props: &impeccable_core::checks::css_scan::CustomProps,
) {
    let mut decls: IndexMap<String, String> = IndexMap::new();
    for d in &rule.declarations {
        decls.insert(js::to_lower_case(&d.prop), d.value.clone());
    }
    let get = |k: &str| decls.get(k).map(|s| s.as_str());
    let first_of = |a: &str, b: &str| -> String {
        match get(a) {
            Some(v) if !v.is_empty() => v.to_string(),
            _ => get(b).unwrap_or("").to_string(),
        }
    };
    let w = css_length_to_px(&resolve_root(
        &first_of("width", "inline-size"),
        root_custom_props,
    ));
    let h = css_length_to_px(&resolve_root(
        &first_of("height", "block-size"),
        root_custom_props,
    ));
    if let (Some(w), Some(h)) = (w, h) {
        if (8.0..=80.0).contains(&w) && (1.0..=6.0).contains(&h) {
            let bg_raw = resolve_root(
                &first_of("background-color", "background"),
                root_custom_props,
            );
            let token = COLOR_TOKEN_RE.find(&bg_raw).map(|m| m.as_str().to_string());
            let c = parse_any_color(Some(token.as_deref().unwrap_or(&bg_raw)));
            if let Some(c) = c {
                let mx = js::math_max3(c.r, c.g, c.b);
                let mn = js::math_min3(c.r, c.g, c.b);
                if c.alpha_or_one() >= 0.1 && mx - mn >= 30.0 {
                    let ids: Vec<NodeId> = doc
                        .query_selector_all(base_selector)
                        .iter()
                        .map(|e| e.id())
                        .collect();
                    for id in ids {
                        doc.set_accent_dash_pseudo(id);
                    }
                }
            }
        }
    }
    let pseudo_pos = js::to_lower_case(get("position").unwrap_or(""));
    if pseudo_pos == "absolute" || pseudo_pos == "fixed" {
        let zero_len = |v: Option<&str>| v.is_some_and(|s| ZERO_LEN_RE.is_match(js::trim(s)));
        let inset_raw = js::trim(get("inset").unwrap_or(""));
        let covers_box = (!inset_raw.is_empty()
            && WS_SPLIT_RE
                .split(inset_raw)
                .all(|t| ZERO_LEN_RE.is_match(t)))
            || ["top", "right", "bottom", "left"]
                .iter()
                .all(|side| zero_len(get(side)))
            || (js::trim(get("width").unwrap_or("")) == "100%"
                && js::trim(get("height").unwrap_or("")) == "100%");
        if covers_box && decls.contains_key("content") {
            let surf_raw = resolve_root(
                &first_of("background-color", "background"),
                root_custom_props,
            );
            let token = COLOR_TOKEN_RE
                .find(&surf_raw)
                .map(|m| m.as_str().to_string());
            let surf = parse_any_color(Some(token.as_deref().unwrap_or(&surf_raw)));
            if let Some(surf) = surf {
                if surf.alpha_or_one() >= 0.9 && !GRADIENT_RE.is_match(&surf_raw) {
                    let ids: Vec<NodeId> = doc
                        .query_selector_all(base_selector)
                        .iter()
                        .map(|e| e.id())
                        .collect();
                    for id in ids {
                        doc.set_pseudo_surface(id, surf);
                    }
                }
            }
        }
    }
}

/// JS: css-cascade.mjs#buildStaticStyleMap(root, staticDoc, cssText, modules, profile, filePath)
pub fn build_static_style_map(
    doc: &mut StaticDocument,
    css_text: &str,
    profile: Option<&dyn ProfileSink>,
    file_path: &str,
) {
    let mut specified: SpecifiedStore<NodeId> = SpecifiedStore::new();
    let mut hover_specified: SpecifiedStore<NodeId> = SpecifiedStore::new();
    let mut placeholder_specified: SpecifiedStore<NodeId> = SpecifiedStore::new();
    let root_custom_props = collect_css_custom_props(css_text);
    let rules = profile::step(
        profile,
        Meta::new("parse-css", "css-rules", file_path),
        || collect_static_css_rules(css_text),
    );

    profile::step(
        profile,
        Meta::new("selector-match", "css-selectors", file_path),
        || {
            for rule in &rules {
                let placeholder_host = if rule.is_hover {
                    None
                } else {
                    placeholder_host_selector(&rule.selector)
                };
                if !rule.is_hover && placeholder_host.is_none() {
                    if let Some(pm) = PSEUDO_RULE_RE.captures(&rule.selector) {
                        let base = pm.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
                        mark_pseudo_rule(doc, rule, &base, &root_custom_props);
                        continue;
                    }
                }
                let match_selector: Option<&str> = if rule.is_hover {
                    rule.match_selector.as_deref()
                } else if let Some(ref host) = placeholder_host {
                    Some(host.as_str())
                } else {
                    Some(rule.selector.as_str())
                };
                let Some(match_selector) = match_selector else {
                    continue;
                };
                let matched: Vec<NodeId> = match doc.compile(match_selector) {
                    Ok(_) => doc
                        .query_selector_all(match_selector)
                        .iter()
                        .map(|e| e.id())
                        .collect(),
                    Err(_) => {
                        profile::record(
                            profile,
                            Meta::new("selector-match", "unsupported-selector", file_path)
                                .with_detail(match_selector),
                        );
                        continue;
                    }
                };
                let store = if rule.is_hover {
                    &mut hover_specified
                } else if placeholder_host.is_some() {
                    &mut placeholder_specified
                } else {
                    &mut specified
                };
                for node in matched {
                    for decl in &rule.declarations {
                        if placeholder_host.is_some()
                            && js::to_lower_case(&decl.prop) != "color"
                        {
                            continue;
                        }
                        let meta = DeclMeta {
                            important: decl.important,
                            specificity: rule.specificity,
                            order: rule.order,
                            inline: false,
                        };
                        apply_static_declaration(store, node, &decl.prop, &decl.value, &meta);
                    }
                }
            }

            let mut inline_order: i64 = rules.len() as i64 + 1;
            let inline_nodes: Vec<(NodeId, String)> = doc
                .all_elements()
                .iter()
                .filter_map(|el| {
                    el.get_attribute("style")
                        .filter(|s| !s.is_empty())
                        .map(|s| (el.id(), s.to_string()))
                })
                .collect();
            for (node, style_text) in inline_nodes {
                for decl in parse_static_style_attribute(&style_text, inline_order) {
                    let meta = DeclMeta {
                        important: decl.important,
                        specificity: [1, 0, 0],
                        order: decl.order,
                        inline: true,
                    };
                    apply_static_declaration(&mut specified, node, &decl.prop, &decl.value, &meta);
                }
                inline_order += 1000;
            }
        },
    );

    profile::step(
        profile,
        Meta::new("cascade", "compute-styles", file_path),
        || {
            compute_styles(doc, &specified, &hover_specified, &placeholder_specified);
        },
    );
}

/// The `computeNode` walk over every `tag`-typed element, root children
/// first, parents before children (an explicit stack, so a deep DOM cannot
/// overflow the call stack).
fn compute_styles(
    doc: &mut StaticDocument,
    specified: &SpecifiedStore<NodeId>,
    hover_specified: &SpecifiedStore<NodeId>,
    placeholder_specified: &SpecifiedStore<NodeId>,
) {
    let mut computed: HashMap<NodeId, Rc<StyleValues>> = HashMap::new();
    let mut customs: HashMap<NodeId, Rc<CustomProps>> = HashMap::new();
    let empty_custom: Rc<CustomProps> = Rc::new(CustomProps::new());
    let empty_specified: IndexMap<String, SpecifiedDecl> = IndexMap::new();

    // (node, parent) in pre-order.
    let mut stack: Vec<(NodeId, Option<NodeId>)> = doc
        .root_elements()
        .iter()
        .rev()
        .filter(|e| e.is_plain_tag())
        .map(|e| (e.id(), None))
        .collect();
    let mut hover_out: Vec<(NodeId, StyleValues)> = Vec::new();
    let mut placeholder_out: Vec<(NodeId, StyleValues)> = Vec::new();

    while let Some((node, parent)) = stack.pop() {
        let parent_style: Option<Rc<StyleValues>> = parent.and_then(|p| computed.get(&p).cloned());
        let parent_custom: Rc<CustomProps> = parent
            .and_then(|p| customs.get(&p).cloned())
            .unwrap_or_else(|| empty_custom.clone());
        let specified_map = specified.get(&node).unwrap_or(&empty_specified);

        let mut custom_props: CustomProps = (*parent_custom).clone();
        for (prop, decl) in specified_map {
            if prop.starts_with("--") {
                let resolved = super::checks_shim::resolve_var_refs(&decl.value, &custom_props);
                custom_props.insert(prop.clone(), resolved);
            }
        }

        let mut values: StyleValues = make_default_style();
        for (prop, default) in STATIC_DEFAULT_STYLE {
            let inherited = if is_static_inherited_prop(prop) {
                parent_style.as_ref().and_then(|ps| ps.get(*prop)).cloned()
            } else {
                None
            };
            values.insert(
                prop.to_string(),
                inherited.unwrap_or_else(|| default.to_string()),
            );
        }
        for (prop, decl) in specified_map {
            if prop.starts_with("--") {
                continue;
            }
            let next = normalize_static_css_value(
                prop,
                &decl.value,
                &custom_props,
                parent_style.as_deref(),
                Some(&values),
            );
            values.insert(prop.clone(), next);
        }

        // Hover pass: color / backgroundColor only.
        if let Some(hover_map) = hover_specified.get(&node) {
            let mut hover_values: Option<StyleValues> = None;
            for prop in ["color", "backgroundColor"] {
                let Some(hover_decl) = hover_map.get(prop) else {
                    continue;
                };
                let resting = specified_map.get(prop).map(|d| &d.meta);
                if !compare_static_priority(resting, &hover_decl.meta) {
                    continue;
                }
                let next = normalize_static_css_value(
                    prop,
                    &hover_decl.value,
                    &custom_props,
                    parent_style.as_deref(),
                    Some(&values),
                );
                if values.get(prop).map(|s| s.as_str()) == Some(next.as_str()) {
                    continue;
                }
                let hv = hover_values.get_or_insert_with(|| values.clone());
                hv.insert(prop.to_string(), next);
            }
            if let Some(hv) = hover_values {
                hover_out.push((node, hv));
            }
        }

        if let Some(ph_map) = placeholder_specified.get(&node) {
            if let Some(color_decl) = ph_map.get("color") {
                let next = normalize_static_css_value(
                    "color",
                    &color_decl.value,
                    &custom_props,
                    Some(&values),
                    Some(&values),
                );
                let mut ph_style = StyleValues::default();
                ph_style.insert("color".to_string(), next);
                placeholder_out.push((node, ph_style));
            }
        }

        let style_rc = Rc::new(values);
        computed.insert(node, style_rc);
        customs.insert(node, Rc::new(custom_props));

        if let Some(el) = doc.element(node) {
            let children = el.children();
            for child in children.iter().rev() {
                stack.push((child.id(), Some(node)));
            }
        }
    }

    for (node, style) in computed {
        doc.set_style(
            node,
            Rc::try_unwrap(style).unwrap_or_else(|rc| (*rc).clone()),
        );
    }
    for (node, style) in hover_out {
        doc.set_hover_style(node, style);
    }
    for (node, style) in placeholder_out {
        doc.set_placeholder_style(node, style);
    }
}

/// `STATIC_DEFAULT_STYLE[prop]` lookup re-exported for the adapters.
pub fn default_value(prop: &str) -> Option<&'static str> {
    static_default_style(prop)
}

#[cfg(test)]
mod linked_stylesheet_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A temp directory removed when the test ends.
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl std::ops::Deref for Scratch {
        type Target = std::path::Path;
        fn deref(&self) -> &std::path::Path {
            &self.0
        }
    }

    fn scratch() -> Scratch {
        static N: AtomicUsize = AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "impeccable-linkcss-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }

    fn css_of(project: &std::path::Path, page_dir: &str, href: &str) -> (String, Vec<String>) {
        let dir = project.join(page_dir);
        std::fs::create_dir_all(&dir).unwrap();
        let html = format!(
            r#"<html><head><link rel="stylesheet" href="{href}"></head><body></body></html>"#
        );
        let doc = StaticDocument::parse(&html);
        let warnings = std::cell::RefCell::new(Vec::new());
        let warn = |m: &str| warnings.borrow_mut().push(m.to_string());
        let css = collect_static_css_text(&doc, &dir, None, "page.html", Some(&warn));
        (css, warnings.into_inner())
    }

    #[test]
    fn a_relative_href_inside_the_project_is_read() {
        let root = scratch();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("css")).unwrap();
        std::fs::write(root.join("css/app.css"), ".a{color:red}").unwrap();
        let (css, warnings) = css_of(&root, "pages/deep", "../../css/app.css");
        assert!(css.contains(".a{color:red}"), "{css:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_relative_href_cannot_walk_out_of_the_project() {
        // impeccable#38: `../../..` used to reach any absolute path, e.g. a token beside the repo.
        let outer = scratch();
        std::fs::write(outer.join("secret.css"), "SECRET-TOKEN").unwrap();
        let root = outer.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        let (css, warnings) = css_of(&root, "pages", "../../secret.css");
        assert!(!css.contains("SECRET-TOKEN"));
        // Same warning as for a file that does not exist: no existence oracle outside the project.
        let (_, missing) = css_of(&root, "pages", "../../no-such.css");
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0].replace("secret.css", "X"),
            missing[0].replace("no-such.css", "X")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_the_project_cannot_point_out_of_it() {
        let outer = scratch();
        std::fs::write(outer.join("secret.css"), "SECRET-TOKEN").unwrap();
        let root = outer.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::os::unix::fs::symlink(outer.join("secret.css"), root.join("link.css")).unwrap();
        let (css, _) = css_of(&root, "", "link.css");
        assert!(!css.contains("SECRET-TOKEN"));
    }

    #[cfg(unix)]
    #[test]
    fn a_device_or_oversized_file_is_not_read_whole() {
        // impeccable#39: /dev/zero grew the buffer until the process aborted, and a FIFO blocked the open forever.
        // A device INSIDE the boundary, so only the regular-file check refuses it.
        assert!(matches!(
            read_linked_stylesheet(Path::new("/dev"), "/dev/zero"),
            Err(LinkedStylesheetRefusal::Unreadable)
        ));
        let root = scratch();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        std::os::unix::fs::symlink("/dev/zero", root.join("zero.css")).unwrap();
        let made_fifo = std::process::Command::new("mkfifo")
            .arg(root.join("pipe.css"))
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if made_fifo {
            // Inside the project, so only the regular-file check stands between it and a blocking open.
            let (css, warnings) = css_of(&root, "", "pipe.css");
            assert!(css.is_empty() && warnings.len() == 1, "{warnings:?}");
        }
        let big = std::fs::File::create(root.join("big.css")).unwrap();
        big.set_len(MAX_LINKED_STYLESHEET_BYTES + 1).unwrap(); // sparse: no disk used
        let (css, warnings) = css_of(&root, "", "zero.css");
        assert!(css.is_empty() && warnings.len() == 1, "{warnings:?}");
        let (css, warnings) = css_of(&root, "", "big.css");
        assert!(css.is_empty(), "read {} bytes", css.len());
        assert!(warnings[0].contains("larger than"), "{warnings:?}");
    }

    #[test]
    fn exactly_the_cap_is_read() {
        let root = scratch();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        let f = std::fs::File::create(root.join("max.css")).unwrap();
        f.set_len(MAX_LINKED_STYLESHEET_BYTES).unwrap();
        let boundary = std::fs::canonicalize(&*root).unwrap();
        let bytes = read_linked_stylesheet(&boundary, &root.join("max.css").to_string_lossy());
        assert_eq!(
            bytes.ok().map(|b| b.len() as u64),
            Some(MAX_LINKED_STYLESHEET_BYTES)
        );
    }

    #[test]
    fn a_monorepo_page_can_link_a_sibling_package() {
        // The repository (highest `.git`), not the nearest package.json, bounds the read.
        let root = scratch();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("packages/site")).unwrap();
        std::fs::write(root.join("packages/site/package.json"), "{}").unwrap();
        std::fs::create_dir_all(root.join("packages/shared")).unwrap();
        std::fs::write(root.join("packages/shared/x.css"), ".shared{}").unwrap();
        let (css, warnings) = css_of(&root, "packages/site", "../shared/x.css");
        assert!(css.contains(".shared{}"), "{warnings:?}");
    }

    #[test]
    fn a_dotdot_in_the_page_dir_does_not_move_the_boundary() {
        // proj has a marker, evil (its sibling) has none: `proj/../evil` used to get proj as its boundary.
        let root = scratch();
        std::fs::create_dir_all(root.join("proj")).unwrap();
        std::fs::write(root.join("proj/package.json"), "{}").unwrap();
        std::fs::write(root.join("proj/.env.css"), "SECRET-TOKEN").unwrap();
        std::fs::create_dir_all(root.join("evil")).unwrap();
        let html = r#"<html><head><link rel="stylesheet" href="../proj/.env.css"></head></html>"#;
        let doc = StaticDocument::parse(html);
        let dir = root.join("proj/../evil");
        let css = collect_static_css_text(&doc, &dir, None, "page.html", None);
        assert!(!css.contains("SECRET-TOKEN"));
    }

    #[test]
    fn a_root_relative_href_does_not_search_above_the_project() {
        // With the boundary at the page's own directory, `/x.css` above it is neither read nor named.
        let outer = scratch();
        std::fs::write(outer.join("x.css"), "SECRET-TOKEN").unwrap();
        let page = outer.join("site");
        std::fs::create_dir_all(&page).unwrap();
        let (css, warnings) = css_of(&page, "", "/x.css");
        assert!(!css.contains("SECRET-TOKEN"));
        let outside = outer.join("x.css").to_string_lossy().into_owned();
        assert!(
            !warnings.iter().any(|w| w.contains(&outside)),
            "{warnings:?}"
        );
    }
}
