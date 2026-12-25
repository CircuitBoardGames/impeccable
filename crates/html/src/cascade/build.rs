//! The DOM half of `css-cascade.mjs`: `collectStaticCssText`,
//! `buildStaticStyleMap` (rule matching, inline styles, the pseudo-element
//! accent-dash / surface marking, the computed-style pass and the hover
//! pass). Everything here writes into a [`StaticDocument`].
//!
//! `buildBorderOverrideMap` / `buildCustomPropMap` are not ported: they read
//! the jsdom CSSOM (`document.styleSheets`, `rule.style.borderLeft`) which
//! the static document never had, so in the static path they were dead
//! (`customPropMap` is `null`, `overrides` is `null`).

use super::csstree::tokenizer::{nesting, MAX_NESTING};
use super::{
    apply_longhand, collect_static_css_rules, compare_static_priority, expand_rule, growth, value_cost,
    is_static_inherited_prop, make_default_style, normalize_resolved_css_value,
    parse_static_style_attribute, static_default_style, DeclMeta, RuleDecl, SpecifiedDecl,
    SpecifiedStore, StyleValues, STATIC_DEFAULT_STYLE,
};
use crate::dom::StaticDocument;
use crate::profile::{self, Meta, ProfileSink};
use ego_tree::NodeId;
use impeccable_core::checks::css_scan::{collect_css_custom_props, css_length_to_px};
use impeccable_core::checks::measures::{resolve_var_refs_within, Budget, Resolved, VarValue};
use impeccable_core::color::{parse_any_color, Rgba};
use impeccable_common::jsp;
use impeccable_common::scan_path::project_of;
use impeccable_core::js;
use indexmap::IndexMap;
use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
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
        // Canonical and inside the boundary: through an in-tree symlink to an outside path, whether that path exists
        // must not change which candidate wins, and so what the warning names (review of impeccable#38).
        if std::fs::canonicalize(&candidate)
            .is_ok_and(|real| real.starts_with(boundary) && real.is_file())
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

/// The project root a linked stylesheet must stay inside (impeccable#38), for an already-canonical `dir` and the
/// canonical home directory: the NEAREST ancestor holding `.git`, else the nearest holding `package.json`, else `dir`
/// itself.
/// - Nearest `.git`, not highest: a monorepo has one `.git`, at its root, so its pages still reach sibling packages,
///   while a clone or submodule with its OWN `.git`, nested in another working tree (`~/src/.git`, a gitignored
///   `vendor/`), is bounded by it. A tree with no `.git` of its own still gets the outer one.
/// - The walk never reaches `home` or `/`: a downloaded site with no marker of its own must not inherit a dotfiles
///   repo at `~/.git` or a stray `/package.json`.
/// - The boundary is never `/`, `home` or a directory holding `home`. A marker that would be one (home inside a
///   project) gives way to the page's own directory; a page whose own directory is one (`~/index.html` would
///   otherwise read `~/.ssh`) gets `None`, and no linked stylesheet is read.
/// - With no home directory known, or `HOME=/`, markers are not consulted at all and the page's own directory bounds
///   it: a missing home must not remove the stop.
fn linked_stylesheet_boundary(dir: &Path, home: Option<&Path>) -> Option<std::path::PathBuf> {
    let home = home.filter(|h| h.parent().is_some());
    let allowed = |d: &Path| d.parent().is_some() && !home.is_some_and(|h| h.starts_with(d));
    let fallback = allowed(dir).then(|| dir.to_path_buf());
    let Some(home) = home else {
        return fallback;
    };
    match project_of(dir, Some(home)) {
        Some(marked) if allowed(&marked) => Some(marked),
        _ => fallback,
    }
}

/// `boundary`, not above the canonical `scan_root` (impeccable#77): a marker between the home and what the user chose
/// to scan (`~/src/.git`, a stray `~/Downloads/package.json`) belongs to something else. For a page outside the scan
/// root, which only a link inside the project leads to, it is the page's own directory.
fn bounded_by_scan_root(boundary: PathBuf, dir: &Path, scan_root: &Path) -> PathBuf {
    if boundary.starts_with(scan_root) {
        boundary
    } else if dir.starts_with(scan_root) {
        scan_root.to_path_buf()
    } else {
        dir.to_path_buf()
    }
}

/// Why a linked stylesheet was not read.
enum LinkedStylesheetRefusal {
    /// Missing, unreadable, not a regular file, or outside the project. One case on purpose: the warning must
    /// not tell a scanned page which paths outside its project exist (impeccable#38).
    Unreadable,
    TooLarge,
    /// Inside the project, and above what was scanned. Told by the path alone, so it does not say whether it exists.
    AboveScanRoot,
    /// By the name in the href, so it does not say whether it exists.
    NotAStylesheet,
}

/// Whether the path has the name of a stylesheet. A page can link any file as one, and `../.env` or
/// `../statement.csv` can lie inside of the boundary (impeccable#77).
fn is_named_as_stylesheet(path: &Path) -> bool {
    const NAMES: [&str; 8] = ["css", "scss", "sass", "less", "styl", "stylus", "pcss", "postcss"];
    path.extension()
        .is_some_and(|ext| NAMES.iter().any(|n| ext.eq_ignore_ascii_case(n)))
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
    // The name again, of what a link leads to: `app.css -> ../.env`.
    if !target.starts_with(boundary) || !is_named_as_stylesheet(&target) {
        return Err(LinkedStylesheetRefusal::Unreadable);
    }
    let file = open_linked_stylesheet(&target).map_err(|_| LinkedStylesheetRefusal::Unreadable)?;
    // The OPENED file is checked, not the path: a FIFO, device or bigger file swapped in after the containment check
    // is still refused.
    let meta = file
        .metadata()
        .map_err(|_| LinkedStylesheetRefusal::Unreadable)?;
    if !meta.is_file() {
        return Err(LinkedStylesheetRefusal::Unreadable);
    }
    if meta.len() > MAX_LINKED_STYLESHEET_BYTES {
        return Err(LinkedStylesheetRefusal::TooLarge);
    }
    // Bounded even if the file grows between the stat and the read.
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_LINKED_STYLESHEET_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| LinkedStylesheetRefusal::Unreadable)?;
    if bytes.len() as u64 > MAX_LINKED_STYLESHEET_BYTES {
        return Err(LinkedStylesheetRefusal::TooLarge);
    }
    Ok(bytes)
}

/// Open without blocking: opening a FIFO for reading blocks until a writer appears (impeccable#39), so it is opened
/// non-blocking and refused by the caller's check on the open file. `O_NOFOLLOW`: `target` is canonical, so a
/// symlink in its last component was swapped in after the containment check. A directory swapped in higher up is
/// not caught here; that needs `openat2(RESOLVE_BENEATH)`.
#[cfg(unix)]
fn open_linked_stylesheet(target: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(target)
}

/// No non-blocking open here, so a non-file is refused before it is opened.
#[cfg(not(unix))]
fn open_linked_stylesheet(target: &Path) -> std::io::Result<std::fs::File> {
    if !std::fs::metadata(target)?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    std::fs::File::open(target)
}

/// The CSS that the static engine read for a page.
#[derive(Debug, Default)]
pub struct StaticCss {
    /// All of it, for the cascade.
    pub cascade: String,
    /// The same without the linked sheets that the caller ignores, for the page-level pattern scan.
    pub patterns: String,
    /// Some of the page's CSS was not read: a remote sheet (other than a font service, which carries no box rules), or one
    /// that is not there, that is refused, or that is too long or too deep.
    pub unread: bool,
}


/// JS: css-cascade.mjs#collectStaticCssText(root, fileDir, profile, filePath, modules)
/// The text of every `<style>` element plus every local `<link rel=stylesheet>`
/// resolved relative to `file_dir` (query/hash stripped), joined with `\n`.
/// `warn` receives the JS `process.stderr.write` notice for an unreadable
/// linked stylesheet (once per resolved path per scan).
pub fn collect_static_css_text(
    doc: &StaticDocument,
    file_dir: &Path,
    scan_root: Option<&Path>,
    profile: Option<&dyn ProfileSink>,
    file_path: &str,
    warn: Option<&dyn Fn(&str)>,
    ignored: Option<&dyn Fn(&str) -> bool>,
) -> StaticCss {
    let home = std::env::home_dir().and_then(|h| std::fs::canonicalize(h).ok());
    collect_static_css_text_below(doc, file_dir, home.as_deref(), scan_root, profile, file_path, warn, ignored)
}

/// `collect_static_css_text` with the home directory given, so a test can bound the marker walk to its own scratch
/// directory whatever lies above `TMPDIR`.
#[allow(clippy::too_many_arguments)]
fn collect_static_css_text_below(
    doc: &StaticDocument,
    file_dir: &Path,
    home: Option<&Path>,
    scan_root: Option<&Path>,
    profile: Option<&dyn ProfileSink>,
    file_path: &str,
    warn: Option<&dyn Fn(&str)>,
    ignored: Option<&dyn Fn(&str) -> bool>,
) -> StaticCss {
    struct Texts {
        cascade: Vec<String>,
        patterns: Vec<String>,
        unread: bool,
    }
    let mut css = Texts { cascade: Vec::new(), patterns: Vec::new(), unread: false };
    let mut warned_missing_stylesheets: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let too_deep = |what: &str| {
        if let Some(warn) = warn {
            warn(&format!(
                "impeccable detect: {what} has brackets nested more than {MAX_NESTING} deep and was skipped; color and custom-property rules will be incomplete\n"
            ));
        }
    };
    for style_el in doc.query_selector_all("style") {
        let text = style_el.text_content();
        if nesting(&text) <= MAX_NESTING {
            css.patterns.push(text.clone());
            css.cascade.push(text);
        } else {
            css.unread = true;
            too_deep(&format!("a <style> of {file_path}"));
        }
    }
    // Canonical first: a `..` in file_dir (a hook or library caller passes it through) must not make the boundary
    // walk land on a directory that is not an ancestor of the page (review of impeccable#38). A dir that cannot be
    // canonicalized has no boundary, and nothing is read.
    // JS-PARITY: the JS resolves hrefs against the lexical dir. Through a symlinked page dir, `../x.css` here is the
    // file beside the REAL dir, and warnings print canonical paths.
    let canonical_dir = std::fs::canonicalize(file_dir).ok();
    let project = canonical_dir
        .as_deref()
        .and_then(|dir| linked_stylesheet_boundary(dir, home));
    let boundary = match (&project, scan_root, canonical_dir.as_deref()) {
        (Some(project), Some(root), Some(dir)) => {
            Some(bounded_by_scan_root(project.clone(), dir, root))
        }
        _ => project.clone(),
    };
    let lexical_dir = file_dir.to_string_lossy().into_owned();
    let file_dir = canonical_dir.unwrap_or_else(|| file_dir.to_path_buf());
    let file_dir_str = file_dir.to_string_lossy().into_owned();
    // With no boundary the root-relative search stops at the page's own dir, and every read is refused.
    let boundary_str = boundary
        .as_deref()
        .unwrap_or(&file_dir)
        .to_string_lossy()
        .into_owned();
    for link in doc.query_selector_all("link") {
        let rel = link.get_attribute("rel").unwrap_or("");
        let href = link.get_attribute("href").unwrap_or("");
        if !STYLESHEET_REL_RE.is_match(rel) || href.is_empty() {
            continue;
        }
        if REMOTE_HREF_RE.is_match(href) {
            css.unread |= !FONT_STYLESHEET_RE.is_match(href);
            continue;
        }
        let css_path = resolve_linked_css_path(&file_dir_str, href, &boundary_str);
        let read = profile::step(
            profile,
            Meta::new("preprocess", "inline-linked-stylesheet", file_path).with_detail(href),
            || match &boundary {
                _ if !is_named_as_stylesheet(Path::new(&css_path)) => {
                    Err(LinkedStylesheetRefusal::NotAStylesheet)
                }
                Some(boundary)
                    if !Path::new(&css_path).starts_with(boundary)
                        && project.as_ref().is_some_and(|p| Path::new(&css_path).starts_with(p)) =>
                {
                    Err(LinkedStylesheetRefusal::AboveScanRoot)
                }
                Some(boundary) => read_linked_stylesheet(boundary, &css_path),
                None => Err(LinkedStylesheetRefusal::Unreadable),
            },
        );
        css.unread |= read.is_err();
        match read {
            Ok(bytes) => {
                let text = String::from_utf8_lossy(&bytes).into_owned();
                if nesting(&text) <= MAX_NESTING {
                    let lexical = || resolve_linked_css_path(&lexical_dir, href, &boundary_str);
                    if !ignored.is_some_and(|ignores| ignores(&css_path) || ignores(&lexical())) {
                        css.patterns.push(text.clone());
                    }
                    css.cascade.push(text);
                } else {
                    css.unread = true;
                    if warned_missing_stylesheets.insert(css_path.clone()) {
                        too_deep(&format!("linked stylesheet {href}"));
                    }
                }
            }
            Err(LinkedStylesheetRefusal::TooLarge) => {
                if warned_missing_stylesheets.insert(css_path.clone()) {
                    if let Some(warn) = warn {
                        warn(&format!(
                            "impeccable detect: linked stylesheet {href} is larger than {MAX_LINKED_STYLESHEET_BYTES} bytes and was skipped; color and custom-property rules will be incomplete\n"
                        ));
                    }
                }
            }
            Err(LinkedStylesheetRefusal::NotAStylesheet) => {
                if warned_missing_stylesheets.insert(css_path.clone()) {
                    if let Some(warn) = warn {
                        warn(&format!(
                            "impeccable detect: linked stylesheet {href} does not have the name of a stylesheet and was not read; color and custom-property rules will be incomplete\n"
                        ));
                    }
                }
            }
            Err(LinkedStylesheetRefusal::AboveScanRoot) => {
                if warned_missing_stylesheets.insert(css_path.clone()) {
                    if let Some(warn) = warn {
                        warn(&format!(
                            "impeccable detect: linked stylesheet {href} is outside of the scanned directory ({boundary_str}) and was not read; color and custom-property rules will be incomplete. To include it, run the scan from a directory that holds both\n"
                        ));
                    }
                }
            }
            Err(LinkedStylesheetRefusal::Unreadable) => {
                if warned_missing_stylesheets.insert(css_path.clone()) {
                    if let Some(warn) = warn {
                        // `/x.css` is looked for from the page up to the boundary, so it says nothing of where it was
                        // not looked for.
                        let hint = if href.starts_with('/') && boundary != project {
                            format!(". It may lie outside of the scanned directory ({boundary_str}): to include it, run the scan from a directory that holds both")
                        } else {
                            String::new()
                        };
                        warn(&format!(
                            "impeccable detect: could not read linked stylesheet {href} (resolved to {css_path}); color and custom-property rules will be incomplete{hint}\n"
                        ));
                    }
                }
            }
        }
    }
    // What one sheet leaves open goes on in the next one, so together they can be deeper than each.
    let (all, patterns) = (css.cascade.join("\n"), css.patterns.join("\n"));
    if css.cascade.len() > 1 && nesting(&all) > MAX_NESTING {
        too_deep(&format!("the CSS of {file_path}, taken together,"));
        return StaticCss { unread: true, ..StaticCss::default() };
    }
    StaticCss { cascade: all, patterns, unread: css.unread }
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
    root.resolve(raw)
}

/// What a `::before` / `::after` rule paints, the same for each selector of its list.
struct PseudoPaint {
    dash: bool,
    /// It is stretched over its element with a raster image.
    picture: bool,
    surface: Option<Rgba>,
}

/// The `::before` / `::after` rule pre-pass: mark base-selector matches whose
/// pseudo paints a short chromatic dash (`setAccentDashPseudo`) or a
/// full-cover opaque surface (`setPseudoSurface`).
fn mark_pseudo_rule(doc: &mut StaticDocument, paint: &PseudoPaint, base_selector: &str) {
    if !paint.dash && !paint.picture && paint.surface.is_none() {
        return;
    }
    let ids: Vec<NodeId> = doc.query_page_selector(base_selector).iter().map(|e| e.id()).collect();
    for id in ids {
        if paint.dash {
            doc.set_accent_dash_pseudo(id);
        }
        if paint.picture {
            doc.set_pseudo_picture(id);
        }
        if let Some(surface) = paint.surface {
            doc.set_pseudo_surface(id, surface);
        }
    }
}

fn pseudo_paint(
    decls: &IndexMap<String, String>,
    root_custom_props: &impeccable_core::checks::css_scan::CustomProps,
) -> PseudoPaint {
    let mut paint = PseudoPaint { dash: false, picture: false, surface: None };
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
                    paint.dash = true;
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
        // A pseudo stretched over its element and painting a raster image is a
        // picture under that element's content: the hero photo written as
        // `.hero::before { position: absolute; inset: 0; background: url() }`.
        // The contrast pass stands down over it, as it does over an `<img>`.
        if covers_box
            && decls.contains_key("content")
            && js::to_lower_case(&first_of("background-image", "background")).contains("url(")
        {
            paint.picture = true;
        }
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
                    paint.surface = Some(surf);
                }
            }
        }
    }
    paint
}

/// What the styles of a page may take. A list of selectors with many properties, or a long value for many elements, could else take the
/// square of the page (impeccable#160). A rule or a `style` attribute that does not fit is skipped as a whole, with a warning.
struct StyleBudget {
    /// Of memory: a gigabyte, room for some more values on each element, and 150 bytes for each of the source. A table cell of a page with
    /// Tailwind has 90 of them, and takes 20,000; a page that is one `<p>` after the other has three. A table of `<td>1</td>` with
    /// Tailwind has room for some 120,000 of them.
    bytes: i64,
    /// Of values that are set, also in the place of another, where a thousand bytes count as one more: some seconds.
    sets: usize,
}

type Longhand = (String, String, bool);

/// Longhands of a rule, with what they cost on one element.
struct Longhands {
    all: Vec<Longhand>,
    bytes: usize,
}

impl Longhands {
    fn new(all: Vec<Longhand>) -> Self {
        let bytes = all.iter().map(|(prop, value, _)| value_cost(prop, value)).sum();
        Longhands { all, bytes }
    }

    fn only(&self, props: &[&str]) -> Self {
        Longhands::new(self.all.iter().filter(|(prop, ..)| props.contains(&prop.as_str())).cloned().collect())
    }
}

/// What is read of a rule: for an element all of it, for its hover state and its placeholder only their colors.
struct Expanded {
    own: Longhands,
    hover: Longhands,
    placeholder: Longhands,
}

impl StyleBudget {
    fn of(doc: &StaticDocument) -> Self {
        Self::new(doc.all_elements().len(), doc.bytes)
    }

    fn new(elements: usize, source: usize) -> Self {
        StyleBudget { bytes: 1_000_000_000 + 4_000 * elements as i64 + 150 * source as i64, sets: 20_000_000 + 100 * elements }
    }

    /// Sets `longhands` on each of `nodes`, or on none if there is no room for all of it.
    fn apply(&mut self, store: &mut SpecifiedStore<NodeId>, nodes: &[NodeId], longhands: &Longhands, meta: &DeclMeta) -> bool {
        if longhands.all.is_empty() {
            return true;
        }
        let sets = nodes.len().saturating_mul(longhands.all.len() + longhands.bytes / 1_000);
        if sets > self.sets {
            return false;
        }
        self.sets -= sets;
        let of = |important: bool| DeclMeta { important, ..meta.clone() };
        // Most often there is room even if none of it is there yet. Else it is counted before anything is set.
        if nodes.len().saturating_mul(longhands.bytes) as i64 > self.bytes {
            let mut grown = 0;
            for map in nodes.iter().map(|node| store.get(node)) {
                grown += longhands.all.iter().filter_map(|(prop, value, important)| growth(map, prop, value, &of(*important))).sum::<i64>();
            }
            if grown > self.bytes {
                return false;
            }
        }
        for node in nodes {
            let map = store.of(*node);
            for (prop, value, important) in &longhands.all {
                self.bytes -= apply_longhand(map, prop, value, &of(*important));
            }
        }
        true
    }
}

/// The selector by which a rule finds its elements: without `:hover`, or without the `::before` or the placeholder that it is for.
fn host_selector(rule: &super::CssRule) -> Option<String> {
    if rule.is_hover {
        return rule.match_selector.clone();
    }
    let before = || PSEUDO_RULE_RE.captures(&rule.selector).map(|pm| pm.get(1).map_or("", |m| m.as_str()).to_string());
    placeholder_host_selector(&rule.selector).or_else(before).or_else(|| Some(rule.selector.clone()))
}

/// What is made of the declarations of a rule, for the next selector of its list.
type OfRule<T> = Option<(Rc<[RuleDecl]>, T)>;

/// JS: css-cascade.mjs#buildStaticStyleMap(root, staticDoc, cssText, modules, profile, filePath)
pub fn build_static_style_map(
    doc: &mut StaticDocument,
    css_text: &str,
    profile: Option<&dyn ProfileSink>,
    file_path: &str,
) {
    let budget = StyleBudget::of(doc);
    build_within(doc, css_text, profile, file_path, budget);
}

fn build_within(
    doc: &mut StaticDocument,
    css_text: &str,
    profile: Option<&dyn ProfileSink>,
    file_path: &str,
    mut budget: StyleBudget,
) {
    let mut specified: SpecifiedStore<NodeId> = SpecifiedStore::new();
    let mut hover_specified: SpecifiedStore<NodeId> = SpecifiedStore::new();
    let mut placeholder_specified: SpecifiedStore<NodeId> = SpecifiedStore::new();
    let root_custom_props = collect_css_custom_props(css_text);
    // Selectors of radius rules the matcher refuses: the side-accent gate
    // cannot read their corners, so the elements they may reach stay unknown.
    let mut refused_radius_selectors: Vec<String> = Vec::new();
    let rules = profile::step(
        profile,
        Meta::new("parse-css", "css-rules", file_path),
        || collect_static_css_rules(css_text),
    );

    profile::step(
        profile,
        Meta::new("selector-match", "css-selectors", file_path),
        || {
            // The selectors of a list share the declarations of their rule.
            let mut expanded: OfRule<Expanded> = None;
            let mut paint: OfRule<PseudoPaint> = None;
            doc.expect_page_selectors(rules.iter().filter_map(host_selector));
            for rule in &rules {
                let placeholder_host = if rule.is_hover {
                    None
                } else {
                    placeholder_host_selector(&rule.selector)
                };
                if !rule.is_hover && placeholder_host.is_none() {
                    if let Some(pm) = PSEUDO_RULE_RE.captures(&rule.selector) {
                        let base = pm.get(1).map(|m| m.as_str()).unwrap_or("").to_string();
                        if !paint.as_ref().is_some_and(|(of, _)| Rc::ptr_eq(of, &rule.declarations)) {
                            let decls = rule.declarations.iter().map(|d| (js::to_lower_case(&d.prop), d.value.clone())).collect();
                            paint = Some((rule.declarations.clone(), pseudo_paint(&decls, &root_custom_props)));
                        }
                        if let Some((_, paint)) = &paint {
                            mark_pseudo_rule(doc, paint, &base);
                        }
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
                // A radius that the cascade does not get to apply is one that the side-accent check has to know of.
                let sets_radius = || !rule.is_hover && rule.declarations.iter().any(|d| is_radius_property(&d.prop));
                let matched: Vec<NodeId> = match doc.compile(match_selector) {
                    Ok(_) => doc
                        .query_page_selector(match_selector)
                        .iter()
                        .map(|e| e.id())
                        .collect(),
                    Err(_) => {
                        profile::record(
                            profile,
                            Meta::new("selector-match", "unsupported-selector", file_path)
                                .with_detail(match_selector),
                        );
                        if sets_radius() {
                            refused_radius_selectors.push(match_selector.to_string());
                        }
                        continue;
                    }
                };
                if matched.is_empty() {
                    if doc.given_up.borrow().contains(match_selector) && sets_radius() {
                        refused_radius_selectors.push(match_selector.to_string());
                    }
                    continue;
                }
                if !expanded.as_ref().is_some_and(|(of, _)| Rc::ptr_eq(of, &rule.declarations)) {
                    let own = Longhands::new(expand_rule(&rule.declarations));
                    let (hover, placeholder) = (own.only(&["color", "backgroundColor"]), own.only(&["color"]));
                    expanded = Some((rule.declarations.clone(), Expanded { own, hover, placeholder }));
                }
                let Some((_, of_rule)) = &expanded else { continue };
                let (store, longhands) = if rule.is_hover {
                    (&mut hover_specified, &of_rule.hover)
                } else if placeholder_host.is_some() {
                    (&mut placeholder_specified, &of_rule.placeholder)
                } else {
                    (&mut specified, &of_rule.own)
                };
                let meta = DeclMeta { important: false, specificity: rule.specificity, order: rule.order, inline: false };
                if !budget.apply(store, &matched, longhands, &meta) {
                    doc.skipped_rules += 1;
                    if sets_radius() {
                        refused_radius_selectors.push(match_selector.to_string());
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
                let decls = parse_static_style_attribute(&style_text, inline_order).into_iter();
                let decls: Vec<RuleDecl> = decls.map(|decl| RuleDecl { prop: decl.prop, value: decl.value, important: decl.important }).collect();
                let meta = DeclMeta { important: false, specificity: [1, 0, 0], order: inline_order, inline: true };
                if !budget.apply(&mut specified, &[node], &Longhands::new(expand_rule(&decls)), &meta) {
                    doc.skipped_styles += 1;
                    if decls.iter().any(|d| is_radius_property(&d.prop)) {
                        doc.set_radius_unseen(node);
                    }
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
    mark_side_accent_radius_blind_spots(doc, css_text, &specified, &refused_radius_selectors);
}

/// Whether a property sets a border radius, in CSS or camelCase spelling.
fn is_radius_property(prop: &str) -> bool {
    let key = prop.replace('-', "").to_ascii_lowercase();
    key.starts_with("border") && key.ends_with("radius")
}

static STATE_PSEUDO_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i):(?:hover|focus|focus-visible|focus-within|active)\b")
        .expect("STATE_PSEUDO_RE")
});
static CLASS_ID_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[.#](?:\\.|[-_A-Za-z0-9])+").expect("CLASS_ID_TOKEN_RE"));

/// Record what the side-accent gate needs to fail safe on this page: which
/// elements an applied declaration gave a radius, and which elements a radius
/// the cascade could not apply may reach. The cascade skips rules nested in a
/// style rule, rules inside `@container` and unknown at-rules, and selectors
/// the matcher refuses; a radius there could round a card the cascade reads
/// as square, so the elements those selectors name keep their side accents.
/// A radius under the rounded threshold, one on a pseudo-element, and one
/// behind a hover or focus state cannot round the card at rest.
fn mark_side_accent_radius_blind_spots(
    doc: &mut StaticDocument,
    css_text: &str,
    specified: &SpecifiedStore<NodeId>,
    refused: &[String],
) {
    use impeccable_core::checks::css_scan::{pseudo_stripped_selector, CssHostIndex};
    use impeccable_core::checks::rules::SIDE_ACCENT_MIN_RADIUS_PX;

    let declared: Vec<NodeId> = specified
        .iter()
        .filter(|(_, props)| props.keys().any(|k| is_radius_property(k)))
        .map(|(node, _)| *node)
        .collect();
    for node in declared {
        doc.set_radius_declared(node);
    }

    let at_rest = |s: &str| !s.contains("::") && !s.contains('&') && !STATE_PSEUDO_RE.is_match(s);
    let mut selectors: Vec<String> = refused
        .iter()
        .filter(|s| at_rest(s))
        .map(|s| pseudo_stripped_selector(s))
        .collect();
    if css_text.contains("adius") {
        for rule in CssHostIndex::new(css_text).unapplied_radius_rules() {
            let could_round = rule.corners.to_corners().is_none_or(|c| {
                [c.top_left, c.top_right, c.bottom_right, c.bottom_left]
                    .iter()
                    .any(|v| *v >= SIDE_ACCENT_MIN_RADIUS_PX)
            });
            if !could_round {
                continue;
            }
            selectors.extend(
                rule.selectors
                    .iter()
                    .filter(|s| at_rest(s))
                    .map(|s| pseudo_stripped_selector(s)),
            );
        }
    }
    // As many of them as the page likes, each asked of all its elements.
    let mut looks = 20_000_000usize;
    let mut asked: HashSet<String> = HashSet::new();
    for selector in selectors {
        if selector.is_empty() || !asked.insert(selector.clone()) {
            continue;
        }
        if let Some(ids) = doc.select_ids_quiet(&selector) {
            if doc.given_up.borrow().contains(&selector) {
                doc.set_radius_unseen_everywhere();
                return;
            }
            for id in ids {
                doc.set_radius_unseen(id);
            }
            continue;
        }
        // The matcher refuses the selector: name its element by the classes
        // and id of its last compound, or give up on every element.
        let compound = selector
            .rsplit(|c: char| c.is_whitespace() || matches!(c, '>' | '+' | '~'))
            .next()
            .unwrap_or("");
        let tokens: Vec<String> = CLASS_ID_TOKEN_RE
            .find_iter(compound)
            .map(|m| m.as_str().replace('\\', ""))
            .collect();
        let cost = tokens.len().saturating_mul(doc.all_elements().len());
        if tokens.is_empty() || cost > looks {
            doc.set_radius_unseen_everywhere();
            return;
        }
        looks -= cost;
        let ids: Vec<NodeId> = doc
            .all_elements()
            .iter()
            .filter(|el| {
                tokens.iter().all(|t| match t.strip_prefix('.') {
                    Some(class) => el.class_name().split_whitespace().any(|c| c == class),
                    None => el.id_attr() == &t[1..],
                })
            })
            .map(|el| el.id())
            .collect();
        for id in ids {
            doc.set_radius_unseen(id);
        }
    }
}

static FONT_STYLESHEET_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)^(?:https?:)?//(?:fonts\.googleapis\.com|fonts\.bunny\.net|use\.typekit\.net|p\.typekit\.net|api\.fontshare\.com|fonts\.cdnfonts\.com|rsms\.me)/",
    )
    .expect("FONT_STYLESHEET_RE")
});

/// What one element declares of custom properties; `None` is one that is invalid. An element without any has the scope of its parent, so
/// that nothing is copied for it.
struct CustomScope {
    node: NodeId,
    own: HashMap<String, Option<Resolved>>,
    parent: Option<usize>,
}

fn find_custom_prop<'a>(scopes: &'a [CustomScope], mut at: Option<usize>, name: &str, budget: &Budget) -> VarValue<'a> {
    while let Some(scope) = at.map(|i| &scopes[i]) {
        match scope.own.get(name) {
            Some(Some(value)) => return VarValue::Is { text: value.text.as_str().into(), literal: value.literal },
            Some(None) => return VarValue::Invalid,
            // Each step up is paid for: a page can be deep, and a name long.
            None if !budget.spend(1 + name.len() / 64) => return VarValue::Invalid,
            None => at = scope.parent,
        }
    }
    VarValue::Missing
}

/// A value longer than this is paid for at each element that inherits it.
const SHORT_VALUE: usize = 256;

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
    let mut customs: HashMap<NodeId, Option<usize>> = HashMap::new();
    let mut scopes: Vec<CustomScope> = Vec::new();
    // For the whole document. A value that it has no room for is invalid, which leaves the inherited or the initial one.
    let budget = Budget::new(16 << 20);
    // What came from a declaration or a `var()`, `own` bytes, is there or paid for already. An inherited value is one more copy.
    let keeps = |value: &str, own: usize| value.len() <= SHORT_VALUE.max(own) || budget.spend(value.len());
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
        let mut scope: Option<usize> = parent.and_then(|p| customs.get(&p).copied().flatten());
        let specified_map = specified.get(&node).unwrap_or(&empty_specified);

        for (prop, decl) in specified_map.iter().filter(|(prop, _)| prop.starts_with("--")) {
            // The first one that it declares opens a scope of its own, and each sees those before it.
            if scope.is_none_or(|i| scopes[i].node != node) {
                scopes.push(CustomScope { node, own: HashMap::new(), parent: scope });
                scope = Some(scopes.len() - 1);
            }
            let resolved = resolve_var_refs_within(&decl.value, &|name| find_custom_prop(&scopes, scope, name, &budget), &budget);
            if let Some(own) = scope.map(|i| &mut scopes[i].own) {
                own.insert(prop.clone(), resolved);
            }
        }
        let resolve = |value: &str| {
            let lookup = |name: &str| find_custom_prop(&scopes, scope, name, &budget);
            resolve_var_refs_within(js::trim(value), &lookup, &budget).map(|value| value.text)
        };

        // Every property starts at its default; only an inherited property
        // the parent carries is overwritten here.
        let mut values: StyleValues = make_default_style();
        if let Some(ps) = parent_style.as_ref() {
            for (prop, _) in STATIC_DEFAULT_STYLE {
                if !is_static_inherited_prop(prop) {
                    continue;
                }
                if let Some(inherited) = ps.get(*prop).filter(|value| keeps(value, 0)) {
                    values.insert(prop.to_string(), inherited.clone());
                }
            }
        }
        // Minimal user-agent emphasis styles. Author declarations below
        // still win, including explicit normal/inherit resets.
        if doc.element(node).is_some_and(|el| matches!(el.tag_lower().as_str(), "em" | "i" | "cite" | "dfn" | "var" | "address")) {
            values.insert("fontStyle".to_string(), "italic".to_string());
        }
        for (prop, decl) in specified_map {
            if prop.starts_with("--") {
                continue;
            }
            let Some(resolved) = resolve(&decl.value) else {
                continue;
            };
            let own = resolved.len();
            let next = normalize_resolved_css_value(prop, resolved, parent_style.as_deref(), Some(&values));
            if keeps(&next, own) {
                values.insert(prop.clone(), next);
            }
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
                let Some(resolved) = resolve(&hover_decl.value) else {
                    continue;
                };
                let own = resolved.len();
                let next = normalize_resolved_css_value(prop, resolved, parent_style.as_deref(), Some(&values));
                if values.get(prop).map(|s| s.as_str()) == Some(next.as_str()) || !keeps(&next, own) {
                    continue;
                }
                // Its colors are what is read of it, and all that is kept: the whole style once more would take twice the memory. A long
                // value is no color, and no budget has this copy in it.
                let colors = || values.iter().filter(|(prop, value)| matches!(prop.as_str(), "color" | "backgroundColor") && value.len() <= 1_000).map(|(prop, value)| (prop.clone(), value.clone())).collect();
                let hv = hover_values.get_or_insert_with(colors);
                hv.insert(prop.to_string(), next);
            }
            if let Some(hv) = hover_values {
                hover_out.push((node, hv));
            }
        }

        if let Some(ph_map) = placeholder_specified.get(&node) {
            if let Some(resolved) = ph_map.get("color").and_then(|decl| resolve(&decl.value)) {
                let own = resolved.len();
                let next = normalize_resolved_css_value("color", resolved, Some(&values), Some(&values));
                if keeps(&next, own) {
                    let mut ph_style = StyleValues::default();
                    ph_style.insert("color".to_string(), next);
                    placeholder_out.push((node, ph_style));
                }
            }
        }

        let style_rc = Rc::new(values);
        computed.insert(node, style_rc);
        customs.insert(node, scope);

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

/// impeccable#160: what a rule or a `style` attribute may still take, with limits that are small enough to see.
#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn a_style_is_set_as_a_whole_or_not_at_all() {
        let ten: String = (0..10).map(|i| format!("--x{i}:1;")).collect();
        let long = "y".repeat(2_000);
        // Each of the ten takes 510 bytes, all of them 5,100, and 15 of the values that may be set.
        for (css, body, bytes, sets, skipped, is) in [
            (format!("a{{{ten}}}"), "<a>x</a>", 5_100, 15, (0, 0), "1"),
            (format!("a{{{ten}}}"), "<a>x</a>", 5_099, 15, (1, 0), ""),
            (format!("a{{{ten}}}"), "<a>x</a>", 5_100, 14, (1, 0), ""),
            (format!("a{{{ten}}}"), "<a>x</a><a>y</a>", 10_199, 30, (1, 0), ""),
            // Again for the same element they take time, and no room.
            (format!("a,a,a{{{ten}}}"), "<a>x</a>", 5_100, 45, (0, 0), "1"),
            (format!("a,a,a{{{ten}}}"), "<a>x</a>", 5_100, 44, (1, 0), "1"),
            // A longer value in the place of another needs room, one that does not win needs none, and a small rule after it still fits.
            (format!("a{{--x9:1}}a{{--x9:{long}}}"), "<a>x</a>", 4_000, 99, (1, 0), "1"),
            (format!("a{{--x9:1}}a{{--x9:{long}}}"), "<a>x</a>", 5_000, 99, (0, 0), long.as_str()),
            (format!("#i{{--x9:1}}a{{--x9:{long}}}"), "<a id=i>x</a>", 600, 99, (0, 0), "1"),
            (format!("a{{--x9:{long}}}a{{--x9:1}}"), "<a>x</a>", 600, 99, (1, 0), "1"),
            // In one rule the last value wins, but not over one with `!important`.
            ("a{--x9:2;--x9:1}".into(), "<a>x</a>", 2_000, 99, (0, 0), "1"),
            ("a{--x9:1!important;--x9:2}".into(), "<a>x</a>", 2_000, 99, (0, 0), "1"),
            // `!important` wins over a rule that weighs more, as it does without a budget.
            ("a{--x9:1!important}#i{--x9:2}".into(), "<a id=i>x</a>", 2_000, 99, (0, 0), "1"),
            // Of a hover state and of a placeholder only colors are kept.
            ("a:hover{margin:0;opacity:1}::placeholder{opacity:1}".into(), "<a>x</a>", 0, 0, (0, 0), ""),
            ("a:hover{color:red}::placeholder{color:red}".into(), "<a>x</a>", 0, 99, (2, 0), ""),
            // A `style` attribute costs what it comes to.
            (String::new(), "<a style='border:1px solid red;--x9:1'>x</a>", 2_000, 99, (0, 1), ""),
            (String::new(), "<a style='border:1px solid red;--x9:1'>x</a>", 20_000, 99, (0, 0), "1"),
            (format!("a{{{ten}}}"), "<a style='--x9:1'>x</a><b style='--x9:1'>y</b>", 5_100, 99, (0, 1), "1"),
        ] {
            let mut doc = StaticDocument::parse(&format!("<html><head></head><body>{body}</body></html>"));
            // The width shows which value it is. This rule is the first, and takes 528 bytes on each `<a>`.
            let (css, links) = (format!("a{{width:var(--x9)}}{css}"), body.matches("<a").count());
            build_within(&mut doc, &css, None, "x.html", StyleBudget { bytes: bytes + 528 * links as i64, sets: sets + links });
            let start: String = css.chars().skip(19).take(40).collect();
            assert_eq!((doc.skipped_rules, doc.skipped_styles), skipped, "{start} {body} {bytes} {sets}");
            let width = doc.query_selector_all("a")[0].style()["width"].clone();
            assert_eq!(width == is, !is.is_empty(), "{start} {body} {bytes} {sets}: {:?}", width.chars().take(20).collect::<String>());
        }
    }

    /// impeccable#163: a radius that was not set for want of room can round the card, so its side accent is no finding to drop or to keep.
    #[test]
    fn a_radius_that_there_is_no_room_for_is_not_seen() {
        for (css, body) in [("a{border-radius:9px}", "<a>x</a><b>y</b>"), ("", "<a style='border-radius:9px'>x</a><b>y</b>")] {
            for (bytes, unseen) in [(100_000, [false, false]), (0, [true, false])] {
                let mut doc = StaticDocument::parse(&format!("<html><body>{body}</body></html>"));
                build_within(&mut doc, css, None, "x.html", StyleBudget { bytes, sets: 99 });
                assert_eq!(["a", "b"].map(|tag| doc.query_selector_all(tag)[0].radius_unseen()), unseen, "{css} {bytes}");
            }
        }
    }

    #[test]
    fn a_long_page_has_room_for_its_styles() {
        // A table of 200,000 cells with their Tailwind classes fits. A page of 300,000 `<p>`, 50 values for each, does not.
        assert!(StyleBudget::new(200_000, 200_000 * 90).bytes > 200_000 * 20_500);
        assert!(StyleBudget::new(300_000, 300_000 * 3).bytes < 300_000 * 50 * value_cost("--x", "1") as i64);
        // The `<p>` is all that is in it: 4,000 for the element, and 150 for each of the five bytes.
        assert_eq!(StyleBudget::of(&StaticDocument::parse("<p>é")).bytes, 1_000_004_750);
    }

    #[test]
    fn a_hover_state_keeps_its_colors_alone() {
        let mut doc = StaticDocument::parse("<html><body><a>x</a><b>y</b></body></html>");
        build_static_style_map(&mut doc, "a{background-color:#000000;margin:3px}a:hover{color:#ffffff;margin:4px}b:hover{margin:4px}", None, "x.html");
        let hover = |tag: &str| {
            let style = doc.get_hover_style(doc.query_selector_all(tag)[0].id())?;
            Some((style.iter().count(), ["color", "backgroundColor"].map(|prop| parse_any_color(Some(style[prop].as_str())).map(|color| color.r))))
        };
        assert_eq!((hover("a"), hover("b")), (Some((2, [Some(255.0), Some(0.0)])), None));
    }

    #[test]
    fn the_selectors_of_a_list_share_their_declarations() {
        let rules = collect_static_css_rules("a,b::before,i:hover{color:red}u{color:red}");
        let same = |i: usize| Rc::ptr_eq(&rules[0].declarations, &rules[i].declarations);
        assert_eq!((rules.len(), same(1), same(2), same(3)), (4, true, true, false));
    }

    #[test]
    fn each_rule_paints_its_own_pseudo_element() {
        // What it paints is worked out once for the selectors of a list, and the next rule does not get it.
        let css = "a::before,b::after{width:40px;height:3px;background:red}i::before{color:red}\
            u::before,s::before{content:'';position:absolute;inset:0;background:#00f}q::before{width:40px;height:3px;background:#0f0}";
        let mut doc = StaticDocument::parse("<html><body><a>x</a><b>x</b><i>x</i><u>x</u><s>x</s><q>x</q></body></html>");
        build_static_style_map(&mut doc, css, None, "x.html");
        let painted = |tag: &str| {
            let id = doc.query_selector_all(tag)[0].id();
            (doc.has_accent_dash_pseudo(id), doc.get_pseudo_surface(id).map(|color| color.b))
        };
        assert_eq!(["a", "b", "i", "u", "s", "q"].map(painted), [(true, None), (true, None), (false, None), (false, Some(255.0)), (false, Some(255.0)), (true, None)]);
    }
}

#[cfg(test)]
mod linked_stylesheet_tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A temp directory removed when the test ends. Tests work in `w` inside it and pass the base as the home
    /// directory, so the marker walk stops inside the scratch whatever lies above `TMPDIR`: a `.git` up there would
    /// otherwise be the boundary, and the containment tests would read their secrets (review of impeccable#38).
    struct Scratch {
        base: PathBuf,
        work: PathBuf,
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }
    impl std::ops::Deref for Scratch {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.work
        }
    }
    impl Scratch {
        fn home(&self) -> &Path {
            &self.base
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
        std::fs::create_dir_all(d.join("w")).unwrap();
        let base = std::fs::canonicalize(&d).unwrap();
        Scratch {
            work: base.join("w"),
            base,
        }
    }

    /// The CSS read for a page in `dir` that links `href`, with `home` as the home directory, and its warnings.
    fn css_in(home: &Path, dir: &Path, href: &str) -> (String, Vec<String>) {
        css_scanned_from(home, None, dir, href)
    }

    /// impeccable#156: what is too deep is skipped with a warning, and the other sheets stay.
    #[test]
    fn css_with_too_many_brackets_in_brackets_is_skipped() {
        let deep = |n: usize| format!("{}p{}{{color:red}}", ":is(".repeat(n), ")".repeat(n));
        assert_eq!(nesting(&deep(7)), 7);
        assert_eq!(nesting("a[b]{c:d(e)} @media x{f{g:h}}"), 2);
        assert_eq!(nesting("(}(}("), 3, "closed by its own kind only");
        assert_eq!(nesting("/*(((*/ a::before{content:'((('} b{background:url(x)}"), 1, "not in a comment, a string or a url");
        let d = scratch();
        let read = |sheets: &[String]| {
            let styles: String = sheets.iter().map(|css| format!("<style>{css}</style>")).collect();
            let doc = StaticDocument::parse(&format!("<html><head>{styles}</head><body></body></html>"));
            let warnings = std::cell::RefCell::new(Vec::new());
            let warn = |m: &str| warnings.borrow_mut().push(m.to_string());
            let css = collect_static_css_text_below(&doc, &d, Some(d.home()), None, None, "page.html", Some(&warn), None);
            (css.cascade, warnings.into_inner())
        };
        let (most, more, other) = (deep(MAX_NESTING), deep(MAX_NESTING + 1), "b{color:blue}".to_string());
        assert_eq!(read(&[most.clone(), other.clone()]), (format!("{most}\n{other}"), vec![]));
        let (css, warnings) = read(&[more.clone(), other.clone()]);
        assert_eq!(css, other);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("a <style> of page.html has brackets nested more than 64 deep"), "{warnings:?}");
        std::fs::write(d.join("deep.css"), &more).unwrap();
        let (css, warnings) = css_in(d.home(), &d, "deep.css");
        assert_eq!(css, "");
        assert!(warnings.len() == 1 && warnings[0].contains("linked stylesheet deep.css has brackets nested"), "{warnings:?}");
        let twice = r#"<link rel="stylesheet" href="deep.css">"#.repeat(2);
        let warned = std::cell::Cell::new(0);
        let warn = |_: &str| warned.set(warned.get() + 1);
        collect_static_css_text_below(&StaticDocument::parse(&twice), &d, Some(d.home()), None, None, "page.html", Some(&warn), None);
        assert_eq!(warned.get(), 1, "once for each file");
        // Each is shallow, but none closes what it opens.
        let (css, warnings) = read(&vec!["@media x{".to_string(); MAX_NESTING + 1]);
        assert_eq!(css, "");
        assert!(warnings.len() == 1 && warnings[0].contains("taken together"), "{warnings:?}");
    }

    /// `css_in` for a scan that was started for `scan_root`.
    fn css_scanned_from(
        home: &Path,
        scan_root: Option<&Path>,
        dir: &Path,
        href: &str,
    ) -> (String, Vec<String>) {
        let html = format!(
            r#"<html><head><link rel="stylesheet" href="{href}"></head><body></body></html>"#
        );
        let doc = StaticDocument::parse(&html);
        let warnings = std::cell::RefCell::new(Vec::new());
        let warn = |m: &str| warnings.borrow_mut().push(m.to_string());
        let css =
            collect_static_css_text_below(&doc, dir, Some(home), scan_root, None, "page.html", Some(&warn), None);
        (css.cascade, warnings.into_inner())
    }

    fn css_of(s: &Scratch, project: &Path, page_dir: &str, href: &str) -> (String, Vec<String>) {
        let dir = project.join(page_dir);
        std::fs::create_dir_all(&dir).unwrap();
        css_in(s.home(), &dir, href)
    }

    #[test]
    fn a_relative_href_inside_the_project_is_read() {
        let s = scratch();
        std::fs::write(s.join("package.json"), "{}").unwrap();
        std::fs::create_dir_all(s.join("css")).unwrap();
        std::fs::write(s.join("css/app.css"), ".a{color:red}").unwrap();
        let (css, warnings) = css_of(&s, &s, "pages/deep", "../../css/app.css");
        assert!(css.contains(".a{color:red}"), "{css:?}");
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn a_relative_href_cannot_walk_out_of_the_project() {
        // impeccable#38: `../../..` used to reach any absolute path, e.g. a token beside the repo.
        let s = scratch();
        std::fs::write(s.join("secret.css"), "SECRET-TOKEN").unwrap();
        let root = s.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("package.json"), "{}").unwrap();
        let (css, warnings) = css_of(&s, &root, "pages", "../../secret.css");
        assert!(!css.contains("SECRET-TOKEN"));
        // Same warning as for a file that does not exist: no existence oracle outside the project.
        let (_, missing) = css_of(&s, &root, "pages", "../../no-such.css");
        assert_eq!(warnings.len(), 1);
        assert_eq!(
            warnings[0].replace("secret.css", "X"),
            missing[0].replace("no-such.css", "X")
        );
    }

    #[test]
    fn a_lone_page_cannot_link_above_its_own_dir() {
        // No marker anywhere: the page's own directory bounds it. A downloaded site linking `../x.css` is refused.
        let s = scratch();
        std::fs::write(s.join("x.css"), "SECRET-TOKEN").unwrap();
        std::fs::create_dir_all(s.join("site")).unwrap();
        std::fs::write(s.join("site/own.css"), ".own{}").unwrap();
        let (css, _) = css_of(&s, &s.join("site"), "", "../x.css");
        assert!(!css.contains("SECRET-TOKEN"));
        let (css, _) = css_of(&s, &s.join("site"), "", "own.css");
        assert!(css.contains(".own{}"), "{css:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_inside_the_project_cannot_point_out_of_it() {
        let s = scratch();
        std::fs::write(s.join("secret.css"), "SECRET-TOKEN").unwrap();
        std::fs::create_dir_all(s.join("outside")).unwrap();
        std::fs::write(s.join("outside/secret.css"), "SECRET-TOKEN").unwrap();
        let root = s.join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        // A symlinked file, and a symlinked directory.
        std::os::unix::fs::symlink(s.join("secret.css"), root.join("link.css")).unwrap();
        std::os::unix::fs::symlink(s.join("outside"), root.join("assets")).unwrap();
        let (css, _) = css_of(&s, &root, "", "link.css");
        assert!(!css.contains("SECRET-TOKEN"));
        let (css, _) = css_of(&s, &root, "", "assets/secret.css");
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
        let s = scratch();
        std::fs::write(s.join("package.json"), "{}").unwrap();
        std::os::unix::fs::symlink("/dev/zero", s.join("zero.css")).unwrap();
        let made_fifo = std::process::Command::new("mkfifo")
            .arg(s.join("pipe.css"))
            .status()
            .is_ok_and(|st| st.success());
        assert!(
            made_fifo,
            "mkfifo is needed: without it the FIFO case would pass unchecked"
        );
        // Opened non-blocking, so a missing regular-file check reads 0 bytes and fails here instead of hanging. A
        // blocking open is caught by the timeout; its thread stays parked on the FIFO until the process exits.
        let (tx, rx) = std::sync::mpsc::channel();
        let (home, dir) = (s.home().to_path_buf(), s.to_path_buf());
        std::thread::spawn(move || {
            let _ = tx.send(css_in(&home, &dir, "pipe.css"));
        });
        let (css, warnings) = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("opening the FIFO blocked");
        assert!(css.is_empty() && warnings.len() == 1, "{warnings:?}");
        let big = std::fs::File::create(s.join("big.css")).unwrap();
        big.set_len(MAX_LINKED_STYLESHEET_BYTES + 1).unwrap(); // sparse: no disk used
        let (css, warnings) = css_of(&s, &s, "", "zero.css");
        assert!(css.is_empty() && warnings.len() == 1, "{warnings:?}");
        let (css, warnings) = css_of(&s, &s, "", "big.css");
        assert!(css.is_empty(), "read {} bytes", css.len());
        assert!(warnings[0].contains("larger than"), "{warnings:?}");
    }

    #[test]
    fn exactly_the_cap_is_read() {
        let s = scratch();
        std::fs::write(s.join("package.json"), "{}").unwrap();
        let f = std::fs::File::create(s.join("max.css")).unwrap();
        f.set_len(MAX_LINKED_STYLESHEET_BYTES).unwrap();
        let bytes = read_linked_stylesheet(&s, &s.join("max.css").to_string_lossy());
        assert_eq!(
            bytes.ok().map(|b| b.len() as u64),
            Some(MAX_LINKED_STYLESHEET_BYTES)
        );
    }

    #[test]
    fn a_monorepo_page_can_link_a_sibling_package() {
        // The repository's one `.git`, at its root, not the nearest package.json, bounds the read.
        let s = scratch();
        std::fs::create_dir_all(s.join(".git")).unwrap();
        std::fs::create_dir_all(s.join("packages/site")).unwrap();
        std::fs::write(s.join("packages/site/package.json"), "{}").unwrap();
        std::fs::create_dir_all(s.join("packages/shared")).unwrap();
        std::fs::write(s.join("packages/shared/x.css"), ".shared{}").unwrap();
        let (css, warnings) = css_of(&s, &s, "packages/site", "../shared/x.css");
        assert!(css.contains(".shared{}"), "{warnings:?}");
    }

    #[test]
    fn a_nested_clone_or_submodule_is_bounded_by_its_own_git() {
        // The NEAREST `.git`: a clone inside `~/src/.git`, or a submodule (a `.git` FILE), must not read the outer
        // working tree's other projects.
        let s = scratch();
        std::fs::create_dir_all(s.join(".git")).unwrap();
        std::fs::create_dir_all(s.join("work")).unwrap();
        std::fs::write(s.join("work/.env.css"), "SECRET-TOKEN").unwrap();
        std::fs::create_dir_all(s.join("clone/.git")).unwrap();
        std::fs::create_dir_all(s.join("sub")).unwrap();
        std::fs::write(s.join("sub/.git"), "gitdir: ../.git/modules/sub\n").unwrap();
        for inner in ["clone", "sub"] {
            let (css, _) = css_of(&s, &s.join(inner), "site", "../../work/.env.css");
            assert!(!css.contains("SECRET-TOKEN"), "{inner} read the outer tree");
        }
    }

    // Unix only: on Windows the scratch path is verbatim (`\\?\C:\…`), and joining `..` onto one folds it, so the
    // page dir would hold no `..` and the test would pass whatever the code does.
    #[cfg(unix)]
    #[test]
    fn a_dotdot_in_the_page_dir_does_not_move_the_boundary() {
        // proj has a marker, evil (its sibling) has none: `proj/../evil` used to get proj as its boundary.
        let s = scratch();
        std::fs::create_dir_all(s.join("proj")).unwrap();
        std::fs::write(s.join("proj/package.json"), "{}").unwrap();
        std::fs::write(s.join("proj/.env.css"), "SECRET-TOKEN").unwrap();
        std::fs::create_dir_all(s.join("evil")).unwrap();
        let (css, _) = css_in(s.home(), &s.join("proj/../evil"), "../proj/.env.css");
        assert!(!css.contains("SECRET-TOKEN"));
    }

    #[cfg(unix)] // as above: a verbatim Windows path folds the `..`
    #[test]
    fn a_page_dir_that_cannot_be_canonicalized_reads_nothing() {
        // `ghost` does not exist, so `proj/../ghost` cannot be canonicalized. Its lexical ancestors include proj.
        let s = scratch();
        std::fs::create_dir_all(s.join("proj")).unwrap();
        std::fs::write(s.join("proj/package.json"), "{}").unwrap();
        std::fs::write(s.join("proj/.env.css"), "SECRET-TOKEN").unwrap();
        let (css, warnings) = css_in(s.home(), &s.join("proj/../ghost"), "../proj/.env.css");
        assert!(!css.contains("SECRET-TOKEN"));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[test]
    fn a_root_relative_href_does_not_search_above_the_project() {
        // With the boundary at the page's own directory, `/x.css` above it is neither read nor named.
        let s = scratch();
        std::fs::write(s.join("x.css"), "SECRET-TOKEN").unwrap();
        let page = s.join("site");
        let (css, warnings) = css_of(&s, &page, "", "/x.css");
        assert!(!css.contains("SECRET-TOKEN"));
        let outside = s.join("x.css").to_string_lossy().into_owned();
        assert!(
            !warnings.iter().any(|w| w.contains(&outside)),
            "{warnings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_root_relative_search_through_a_symlink_names_the_same_path_either_way() {
        // A committed `static/probe.css -> /any/path` must not tell the page whether that path exists.
        let s = scratch();
        std::fs::create_dir_all(s.join("outside")).unwrap();
        std::fs::write(s.join("outside/real.css"), "SECRET-TOKEN").unwrap();
        let repo = s.join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("static")).unwrap();
        std::os::unix::fs::symlink(s.join("outside/real.css"), repo.join("static/probe.css"))
            .unwrap();
        std::os::unix::fs::symlink(s.join("outside/gone.css"), repo.join("static/probe2.css"))
            .unwrap();
        let (css, exists) = css_of(&s, &repo, "pages", "/static/probe.css");
        let (_, missing) = css_of(&s, &repo, "pages", "/static/probe2.css");
        assert!(!css.contains("SECRET-TOKEN"));
        assert_eq!(
            exists[0].replace("probe.css", "X"),
            missing[0].replace("probe2.css", "X")
        );
    }

    #[test]
    fn only_a_file_with_the_name_of_a_stylesheet_is_read() {
        let s = scratch();
        std::fs::create_dir_all(s.join("repo/.git")).unwrap();
        let repo = s.join("repo");
        for name in [".env", "statement.csv", "css", "a.scss", "B.CSS"] {
            std::fs::write(repo.join(name), "TEXT").unwrap();
        }
        std::os::unix::fs::symlink(repo.join(".env"), repo.join("app.css")).unwrap();
        for name in [".env", "statement.csv", "css", "gone.csv"] {
            let (css, warnings) = css_of(&s, &repo, "pages", &format!("../{name}"));
            assert_eq!(css, "", "{name}");
            assert!(warnings[0].contains("does not have the name of a stylesheet"), "{warnings:?}");
        }
        let (css, warnings) = css_of(&s, &repo, "pages", "../app.css");
        assert_eq!(css, "");
        assert!(warnings[0].contains("could not read"), "{warnings:?}");
        for href in ["../a.scss", "../B.CSS?v=2"] {
            assert_eq!(css_of(&s, &repo, "pages", href).0, "TEXT", "{href}");
        }
    }

    #[test]
    fn a_marker_above_the_scan_root_does_not_count() {
        // impeccable#77: a downloaded site read its neighbours, by a `.git` or a `package.json` that is not its own.
        let s = scratch();
        let home = s.join("home");
        let site = home.join("src/site");
        std::fs::create_dir_all(site.join("pages")).unwrap();
        std::fs::create_dir_all(site.join("css")).unwrap();
        std::fs::create_dir_all(home.join("src/.git")).unwrap();
        std::fs::write(home.join("src/work.css"), "WORK-SECRET").unwrap();
        std::fs::write(site.join("package.json"), "{}").unwrap();
        std::fs::write(site.join("css/app.css"), ".own{}").unwrap();
        let pages = site.join("pages");
        // The control: with no scan root the outer `.git` is the boundary.
        let (css, _) = css_in(&home, &pages, "../../work.css");
        assert!(css.contains("WORK-SECRET"), "{css:?}");
        let (css, warnings) = css_scanned_from(&home, Some(&site), &pages, "../../work.css");
        assert!(!css.contains("WORK-SECRET"));
        assert!(warnings[0].contains("outside of the scanned directory"), "{warnings:?}");
        // The same words for a file that is not there, and by a root-relative href nothing above is found.
        let (_, missing) = css_scanned_from(&home, Some(&site), &pages, "../../gone.css");
        assert_eq!(warnings[0].replace("work", "X"), missing[0].replace("gone", "X"));
        let (css, warnings) = css_scanned_from(&home, Some(&site), &pages, "/work.css");
        assert!(!css.contains("WORK-SECRET"));
        let (_, missing) = css_scanned_from(&home, Some(&site), &pages, "/gone.css");
        assert!(warnings[0].contains("may lie outside of the scanned directory"), "{warnings:?}");
        assert_eq!(warnings[0].replace("work", "X"), missing[0].replace("gone", "X"));
        // Inside of the scan root all is as before, also through `/css/app.css`.
        for href in ["../css/app.css", "/css/app.css"] {
            let (css, warnings) = css_scanned_from(&home, Some(&site), &pages, href);
            assert!(css.contains(".own{}"), "{href}: {warnings:?}");
        }
        // A project below the scan root still bounds its own pages.
        std::fs::create_dir_all(site.join(".git")).unwrap();
        let (css, warnings) = css_scanned_from(&home, Some(&home.join("src")), &pages, "../../work.css");
        assert!(!css.contains("WORK-SECRET"));
        assert!(warnings[0].contains("could not read"), "{warnings:?}");
        // A page outside of the scan root, by a link in the project: its own directory.
        assert_eq!(
            bounded_by_scan_root(home.join("src"), &pages, &site.join("css")),
            pages
        );
    }

    #[test]
    fn the_boundary_is_never_home_or_above_it() {
        let s = scratch();
        let home = s.join("home");
        std::fs::create_dir_all(home.join(".git")).unwrap(); // a dotfiles repo
        std::fs::create_dir_all(home.join("Downloads/site")).unwrap();
        std::fs::write(home.join("id.css"), "SECRET-TOKEN").unwrap();
        // A page AT home, above it, or at `/` has no boundary: nothing is read.
        assert_eq!(linked_stylesheet_boundary(&home, Some(&home)), None);
        assert_eq!(linked_stylesheet_boundary(&s, Some(&home)), None);
        assert_eq!(
            linked_stylesheet_boundary(Path::new("/"), Some(&home)),
            None
        );
        let (css, warnings) = css_in(&home, &home, "id.css");
        assert!(!css.contains("SECRET-TOKEN"));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        // Below home, the dotfiles repo is never reached: a site with no marker is bounded by its own dir, and a
        // project's package.json is not outranked by `~/.git`.
        let site = home.join("Downloads/site");
        assert_eq!(
            linked_stylesheet_boundary(&site, Some(&home)),
            Some(site.clone())
        );
        std::fs::create_dir_all(home.join("proj/pages")).unwrap();
        std::fs::write(home.join("proj/package.json"), "{}").unwrap();
        assert_eq!(
            linked_stylesheet_boundary(&home.join("proj/pages"), Some(&home)),
            Some(home.join("proj"))
        );
        // No home known: markers are not consulted, and the page's own dir bounds it.
        std::fs::create_dir_all(s.join("proj/.git")).unwrap();
        std::fs::create_dir_all(s.join("proj/site")).unwrap();
        let page = s.join("proj/site");
        assert_eq!(linked_stylesheet_boundary(&page, None), Some(page.clone()));
        assert_eq!(linked_stylesheet_boundary(Path::new("/"), None), None);
        // `HOME=/` (a container user with no passwd entry) is no home, so the page's own dir bounds it.
        assert_eq!(
            linked_stylesheet_boundary(&page, Some(Path::new("/"))),
            Some(page.clone())
        );
    }

    #[test]
    fn home_inside_a_project_still_reads_the_pages_own_dir() {
        // A harness or container can set HOME inside the checkout. The project would hold home, so the page's own
        // dir bounds it instead: its stylesheets are read, the project's others are not.
        let s = scratch();
        let home = s.join("proj/.home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(s.join("proj/.git")).unwrap();
        std::fs::write(s.join("proj/.env.css"), "SECRET-TOKEN").unwrap();
        let pages = s.join("proj/pages");
        std::fs::create_dir_all(&pages).unwrap();
        std::fs::write(pages.join("own.css"), ".own{}").unwrap();
        let (css, warnings) = css_in(&home, &pages, "own.css");
        assert!(css.contains(".own{}"), "{warnings:?}");
        let (css, _) = css_in(&home, &pages, "../.env.css");
        assert!(!css.contains("SECRET-TOKEN"));
    }
}
