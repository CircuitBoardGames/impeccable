//! The static DOM: `StaticDocument` / `StaticElement` from
//! `cli/engine/engines/static-html/css-cascade.mjs`, over an html5ever tree.
//!
//! The JS engine parses with htmlparser2 (`lowerCaseTags: true`) and queries
//! with css-select. Two htmlparser2 quirks the JS wrapper exposes and this
//! port reproduces:
//!
//! - `<script>` and `<style>` nodes have type `script` / `style`, not `tag`.
//!   css-select still matches them (`isTag` is true for all three), so they
//!   appear in `querySelectorAll` results and get element checks run on
//!   them, but `StaticElement.children` / `parentElement` /
//!   `previousElementSibling` / `closest` only walk `tag`-typed nodes and the
//!   cascade never computes a style for them (they read as the default
//!   style). [`StaticElement::is_plain_tag`] is that distinction.
//! - `childNodes` maps every non-text, non-tag child (comments, doctypes,
//!   script/style elements) to a `nodeType: 8` stub.
//!
//! html5ever differs from htmlparser2 in tree construction. What this port
//! normalizes: `<template>` fragments are flattened back under the
//! `<template>` element, and `html` / `head` / `body` elements the source
//! never spelled out are unwrapped again (htmlparser2 never implies them, so
//! a partial keeps its flat top-level shape and `:root` matches each
//! top-level element). What stays different, none of which the fixture
//! corpus exercises (see `tests/oracle_html.rs`; the JS repo's
//! `tests/oracle/DELTAS.md` is where a reviewed delta would be listed):
//!
//! - attribute names: htmlparser2 runs with `lowerCaseAttributeNames: false`,
//!   so `<div CLASS="card" STYLE="...">` has no `class` / `style` for the JS
//!   engine, while html5ever lowercases attribute names (the browser
//!   behavior) and the port sees them;
//! - implied `<tbody>` in tables, `<p>` auto-close on block starts, foster
//!   parenting of stray table content, nested `<a>` (adoption agency), and
//!   `<noscript>` content (raw text here, markup in htmlparser2);
//! - SVG tag names keep their case (`linearGradient`); tag matching is
//!   ASCII case-insensitive on both sides so selectors agree, but
//!   `tagName` reads lowercase as htmlparser2 (`lowerCaseTags`) reports it.

use crate::select::{names, El, Selector, SelectorError, MAX_WORK, WORK_A_BYTE};
use ego_tree::{NodeId, NodeRef};
use html5ever::tree_builder::TreeBuilderOpts;
use html5ever::{ParseOpts, QualName};
use impeccable_core::color::Rgba;
use impeccable_core::js;
use once_cell::sync::Lazy;
use regex::Regex;
use scraper::{Html, Node};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{HashMap, HashSet};

use crate::cascade::StyleValues;

/// The parsed document plus everything the cascade attaches to its nodes.
pub struct StaticDocument {
    pub html: Html,
    /// The parser gave up before the end of the source (impeccable#155).
    pub(crate) cut: bool,
    /// 1-based source line of each element's start tag (empty for a tree
    /// built by [`StaticDocument::new`]).
    lines: HashMap<NodeId, u32>,
    styles: HashMap<NodeId, StyleValues>,
    hover_styles: HashMap<NodeId, StyleValues>,
    placeholder_styles: HashMap<NodeId, StyleValues>,
    accent_dash: HashSet<NodeId>,
    pseudo_surface: HashMap<NodeId, Rgba>,
    pseudo_picture: HashSet<NodeId>,
    pseudo_overlay: HashSet<NodeId>,
    selector_cache: RefCell<HashMap<String, Result<Selector, SelectorError>>>,
    unsupported_selectors: RefCell<Vec<String>>,
    /// Elements some applied declaration gave a border radius.
    radius_declared: HashSet<NodeId>,
    /// Elements a radius the cascade could not apply may reach: a nested
    /// rule, a skipped at-rule, a selector the matcher refuses.
    radius_unseen: HashSet<NodeId>,
    /// A radius the cascade could not apply names no element it can find,
    /// so every element's corners are unknown.
    radius_unseen_everywhere: bool,
    /// The page links a stylesheet the engine did not read.
    unread_stylesheet: bool,
    /// The steps that the page's selectors have left, and those that were given up for want of them (impeccable#159).
    work: Cell<u64>,
    /// The pairs of a selector and an element that the page's CSS has left: each costs something, also if it is no match.
    pairs: Cell<usize>,
    /// How long the source is.
    pub(crate) bytes: usize,
    /// How often the page's CSS still asks for each selector, and whether the pairs for that are paid.
    uses: RefCell<HashMap<String, (usize, bool)>>,
    /// The elements by their names, for the selectors of the page, and all of them; both in document order.
    by_name: OnceCell<(ByName, Elements)>,
    pub(crate) given_up: RefCell<HashSet<String>>,
    /// What the slow ones match. A selector comes again in other rules, and has to be there for all of them or for none.
    answers: RefCell<HashMap<String, Vec<NodeId>>>,
    /// The rules, each for one selector, and the `style` attributes that set too much.
    pub(crate) skipped_rules: usize,
    pub(crate) skipped_styles: usize,
    pub(crate) from_above: RefCell<crate::background::FromAbove>,
    /// What `closest` found, by selector: each element asks for the same few (impeccable#58).
    closest: RefCell<HashMap<String, HashMap<NodeId, Option<NodeId>>>>,
    // What else many elements ask of the same ones, each time over all of the page or of a part of it (impeccable#171).
    /// The popover layer that each clipping container traps.
    pub(crate) trapped: OnceCell<HashMap<NodeId, NodeId>>,
    /// Whether an element holds more text than a control does.
    pub(crate) long_texts: RefCell<HashMap<NodeId, bool>>,
    /// What a box is, by the question.
    pub(crate) kept: RefCell<HashMap<(NodeId, &'static str), bool>>,
    pub(crate) labels: crate::field_label::Labels,
}

impl std::fmt::Debug for StaticDocument {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StaticDocument")
            .field("styles", &self.styles.len())
            .finish()
    }
}

/// JS: `modules.parseDocument(html, { lowerCaseAttributeNames: false, lowerCaseTags: true })`
/// Parse with html5ever, then flatten template fragments.
///
/// Scripting stays enabled (the html5ever default), so `<noscript>` content
/// is raw text. htmlparser2 parses it as markup, but the alternative
/// (`scripting_enabled: false`) moves a head-level `<noscript>`'s prose out
/// to `<body>` as bare text, which the JS never sees; raw text inside the
/// (non-rendered) `noscript` element is the closer match.
pub fn parse_html(source: &str) -> Html {
    parse_html_within_budget(source).0
}

/// And the 1-based source line of every element's start tag, and whether the end of the source was left out, as the parser would have
/// been busy for minutes.
fn parse_html_within_budget(source: &str) -> (Html, HashMap<NodeId, u32>, bool) {
    let opts = ParseOpts {
        tree_builder: TreeBuilderOpts {
            scripting_enabled: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let (mut html, lines, cut) = crate::parse::parse_within_budget(source, opts);
    flatten_fragments(&mut html);
    unwrap_synthesized_wrappers(&mut html, source);
    limit_depth(&mut html);
    (html, lines, cut)
}

/// The line each element's start tag begins on, for the sink of the parser.
/// html5ever reports the line a start tag ends on (its `>`), so the sink walks
/// the source tag by tag alongside the parse to find where it opens; an
/// element the source never spelled out (an implied `<tbody>`) keeps the line
/// of the tag that implied it.
pub(crate) struct Lines<'s> {
    source: &'s str,
    /// Byte offset of each line's first character.
    line_starts: Vec<usize>,
    line: Cell<u64>,
    /// Byte offset of the next source tag not yet matched to an element.
    cursor: Cell<usize>,
    /// Where the scan from a cursor found the next `<`, and of a tag there its length and its end: each element that the parser makes
    /// without a tag of its own looks at the same one again, and it can be as long as the page.
    next: Cell<Option<NextTag>>,
    lines: RefCell<HashMap<NodeId, u32>>,
}

#[derive(Clone, Copy)]
struct NextTag {
    from: usize,
    at: Option<usize>,
    len: usize,
    close: Option<usize>,
}

impl<'s> Lines<'s> {
    pub(crate) fn new(source: &'s str) -> Self {
        let line_starts = std::iter::once(0)
            .chain(source.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        Lines {
            source,
            line_starts,
            line: Cell::new(1),
            cursor: Cell::new(0),
            next: Cell::new(None),
            lines: RefCell::new(HashMap::new()),
        }
    }

    pub(crate) fn set_current(&self, line: u64) {
        self.line.set(line);
    }

    pub(crate) fn record(&self, id: NodeId, name: &QualName) {
        self.lines.borrow_mut().insert(id, self.start_line(name) as u32);
    }

    pub(crate) fn into_inner(self) -> HashMap<NodeId, u32> {
        self.lines.into_inner()
    }

    fn next_tag(&self, from: usize) -> NextTag {
        if let Some(known) = self.next.get().filter(|next| next.from == from) {
            return known;
        }
        let bytes = self.source.as_bytes();
        let at = self.source.get(from..).and_then(|w| w.find('<')).map(|i| from + i);
        let mut next = NextTag { from, at, len: 0, close: None };
        if let Some(i) = at.filter(|i| bytes.get(i + 1).is_some_and(u8::is_ascii_alphabetic)) {
            next.len = bytes[i + 1..]
                .iter()
                .position(|b| b.is_ascii_whitespace() || *b == b'/' || *b == b'>')
                .unwrap_or(bytes.len() - i - 1);
            next.close = tag_close(bytes, i + 1 + next.len);
        }
        self.next.set(Some(next));
        next
    }

    /// The 1-based line holding byte `offset`.
    fn line_of(&self, offset: usize) -> u64 {
        self.line_starts.partition_point(|&start| start <= offset) as u64
    }

    fn start_line(&self, name: &QualName) -> u64 {
        // The element is HTML script, style or the like, whose content the tokenizer reads as text.
        let raw_text = name.ns == html5ever::ns!(html) && RAW_TEXT.contains(&name.local.as_ref());
        let name = name.local.as_ref();
        let end_line = self.line.get();
        let bytes = self.source.as_bytes();
        // In markup, `<` and a letter always opens a tag, so the first one
        // past the cursor (outside comments and `<!...>` / `<?...>`) is the
        // tag html5ever is processing. A tag of another name means this
        // element was implied by it; one that closed on an earlier line was
        // a tag the tree builder dropped. Each step moves the cursor
        // forward, so the scan stays linear on a one-line page.
        let mut at = self.cursor.get();
        let found = loop {
            let known = self.next_tag(at);
            let Some(i) = known.at else {
                break None;
            };
            let next = bytes.get(i + 1).copied().unwrap_or(0);
            if bytes[i..].starts_with(b"<!--") {
                at = self.source[i + 4..].find("-->").map_or(self.source.len(), |end| i + 4 + end + 3);
            } else if next == b'!' || next == b'?' {
                at = self.source[i..].find('>').map_or(self.source.len(), |end| i + end + 1);
            } else if next.is_ascii_alphabetic() {
                let tag = &bytes[i + 1..i + 1 + known.len];
                let close = known.close;
                let close_line = close.map_or(end_line, |c| self.line_of(c));
                let named = tag.eq_ignore_ascii_case(name.as_bytes())
                    || (name == "img" && tag.eq_ignore_ascii_case(b"image"));
                if named && close_line == end_line {
                    break Some((i, close.map_or(bytes.len(), |c| c + 1)));
                }
                if close_line >= end_line {
                    break None;
                }
                at = close.map_or(bytes.len(), |c| c + 1);
            } else {
                at = i + 1;
            }
            self.cursor.set(at);
        };
        match found {
            Some((i, mut cursor)) => {
                // Past the tag's attributes, and past a raw-text element's
                // text (a `<p` in a script string).
                if raw_text {
                    let closing = format!("</{name}");
                    cursor = bytes[cursor..]
                        .windows(closing.len())
                        .position(|w| w.eq_ignore_ascii_case(closing.as_bytes()))
                        .map_or(cursor, |end| cursor + end);
                }
                self.cursor.set(cursor);
                self.line_of(i)
            }
            None => end_line,
        }
    }
}

/// HTML elements whose content the tokenizer reads as text, not markup (an
/// SVG `<title>` is markup).
const RAW_TEXT: [&str; 7] = ["script", "style", "textarea", "title", "xmp", "noscript", "iframe"];

/// The offset of the `>` that closes a start tag whose name ends at `from`,
/// skipping quoted attribute values (`title="a > b"`).
fn tag_close(bytes: &[u8], from: usize) -> Option<usize> {
    let mut quote = None;
    // A quote opens a value only right after `=` (an apostrophe in an
    // unquoted value, `title=don't`, is text).
    let mut after_equals = false;
    for (i, &b) in bytes.iter().enumerate().skip(from) {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if after_equals && (b == b'"' || b == b'\'') => quote = Some(b),
            None if b == b'>' => return Some(i),
            None => {}
        }
        if quote.is_none() && !b.is_ascii_whitespace() {
            after_equals = b == b'=';
        }
    }
    None
}

/// Some elements, and how many pairs it takes to ask each of them once: one, and one more for eight classes.
type Elements = (Vec<NodeId>, usize);
type ByName = HashMap<String, Elements>;

/// The pairs of a selector of the page and an element that are looked at, a long selector for some: some seconds. And this many more for each byte of the page.
const MAX_PAIRS: usize = 60_000_000;
const PAIRS_A_BYTE: usize = 30;

/// The deepest level that an element can be on, where `<html>` is on level 1. It is the one of Chrome's HTML parser: 512 below `<html>`
/// (`kMaximumHTMLParserDOMTreeDepth`), measured in Chromium 156.
const MAX_DEPTH: usize = 513;

/// Put each element that would be deeper than [`MAX_DEPTH`] beside its parent, after it, as Chrome's parser does. All elements stay, in
/// the same order, and a text stays in its element. Many rules walk up from each element, and `:has` in the page's own CSS recurses once for each level: a file nested
/// tens of thousands deep ended the process (impeccable#153).
fn limit_depth(html: &mut Html) {
    let mut next = vec![(html.tree.root().id(), 0)];
    while let Some((id, depth)) = next.pop() {
        let Some(node) = html.tree.get(id) else { continue };
        let children: Vec<NodeId> = node.children().filter(|n| n.value().is_element()).map(|n| n.id()).collect();
        if depth == MAX_DEPTH {
            let mut last = id;
            for &child in &children {
                if let Some(mut last) = html.tree.get_mut(last) {
                    last.insert_id_after(child);
                }
                last = child;
            }
        }
        next.extend(children.into_iter().rev().map(|child| (child, MAX_DEPTH.min(depth + 1))));
    }
}

static HTML_TAG_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"(?i)<html[{}/>]", js::WS_CHARS)).expect("HTML_TAG_RE"));
static HEAD_TAG_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"(?i)<head[{}/>]", js::WS_CHARS)).expect("HEAD_TAG_RE"));
static BODY_TAG_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(&format!(r"(?i)<body[{}/>]", js::WS_CHARS)).expect("BODY_TAG_RE"));
static COMMENT_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?s)<!--.*?-->").expect("COMMENT_RE"));

/// html5ever always synthesizes `<html>`, `<head>` and `<body>`; htmlparser2
/// never does. For every one of the three the source does not spell out
/// (comments stripped first), splice the element's children into its parent
/// at its position and drop it, so a fragment or partial keeps the flat
/// top-level shape the JS engine walks (`:root` then matches each top-level
/// element, `html {}` rules match nothing, and so on).
fn unwrap_synthesized_wrappers(html: &mut Html, source: &str) {
    let stripped = COMMENT_RE.replace_all(source, "");
    let missing: Vec<&str> = [
        ("html", &*HTML_TAG_RE),
        ("head", &*HEAD_TAG_RE),
        ("body", &*BODY_TAG_RE),
    ]
    .into_iter()
    .filter(|(_, re)| !re.is_match(&stripped))
    .map(|(name, _)| name)
    .collect();
    if missing.is_empty() {
        return;
    }
    // Innermost first (body, head, then html) so parents are still present.
    for name in ["body", "head", "html"] {
        if !missing.contains(&name) {
            continue;
        }
        let target = html.tree.root().descendants().find(|n| {
            n.value()
                .as_element()
                .is_some_and(|e| e.name.ns == html5ever::ns!(html) && e.name.local.as_ref() == name)
        });
        let Some(target) = target else {
            continue;
        };
        let id = target.id();
        let children: Vec<NodeId> = target.children().map(|c| c.id()).collect();
        for child in children {
            if let Some(mut t) = html.tree.get_mut(id) {
                t.insert_id_before(child);
            }
        }
        if let Some(mut t) = html.tree.get_mut(id) {
            t.detach();
        }
    }
}

/// Move `<template>` fragment children under the template element and drop
/// the fragment node, so the tree walk sees template content as ordinary
/// descendants (htmlparser2 has no template special-casing).
fn flatten_fragments(html: &mut Html) {
    let fragments: Vec<(NodeId, NodeId)> = html
        .tree
        .root()
        .descendants()
        .filter(|n| n.value().is_fragment())
        .filter_map(|n| n.parent().map(|p| (p.id(), n.id())))
        .collect();
    for (parent, frag) in fragments {
        if let Some(mut p) = html.tree.get_mut(parent) {
            p.reparent_from_id_append(frag);
        }
        if let Some(mut f) = html.tree.get_mut(frag) {
            f.detach();
        }
    }
}

impl StaticDocument {
    /// Wrap a parsed tree.
    pub fn new(html: Html) -> Self {
        StaticDocument {
            html,
            cut: false,
            lines: HashMap::new(),
            styles: HashMap::new(),
            hover_styles: HashMap::new(),
            placeholder_styles: HashMap::new(),
            accent_dash: HashSet::new(),
            pseudo_surface: HashMap::new(),
            pseudo_picture: HashSet::new(),
            pseudo_overlay: HashSet::new(),
            selector_cache: RefCell::new(HashMap::new()),
            unsupported_selectors: RefCell::new(Vec::new()),
            radius_declared: HashSet::new(),
            radius_unseen: HashSet::new(),
            radius_unseen_everywhere: false,
            unread_stylesheet: false,
            work: Cell::new(MAX_WORK),
            pairs: Cell::new(MAX_PAIRS),
            bytes: 0,
            uses: RefCell::default(),
            by_name: OnceCell::new(),
            given_up: RefCell::default(),
            answers: RefCell::default(),
            skipped_rules: 0,
            skipped_styles: 0,
            from_above: RefCell::default(),
            closest: RefCell::default(),
            trapped: OnceCell::new(),
            long_texts: RefCell::default(),
            kept: RefCell::default(),
            labels: Default::default(),
        }
    }

    /// Parse and wrap.
    pub fn parse(source: &str) -> Self {
        let (html, lines, cut) = parse_html_within_budget(source);
        StaticDocument { lines, cut, work: Cell::new(MAX_WORK + WORK_A_BYTE * source.len() as u64), pairs: Cell::new(MAX_PAIRS + PAIRS_A_BYTE * source.len()), bytes: source.len(), ..Self::new(html) }
    }

    fn root(&self) -> NodeRef<'_, Node> {
        self.html.tree.root()
    }

    /// Wrap a node id as an element (None when it is not an element).
    pub fn element(&self, id: NodeId) -> Option<StaticElement<'_>> {
        let node = self.html.tree.get(id)?;
        node.value()
            .is_element()
            .then_some(StaticElement { doc: self, node })
    }

    fn wrap<'a>(&'a self, node: NodeRef<'a, Node>) -> StaticElement<'a> {
        StaticElement { doc: self, node }
    }

    /// Compile (and cache) a selector; `Err` where `Selector::parse` refuses it. The
    /// first failure of each selector text is recorded for the parity report.
    pub fn compile(&self, selector: &str) -> Result<Selector, SelectorError> {
        if let Some(r) = self.selector_cache.borrow().get(selector) {
            return r.clone();
        }
        let r = Selector::parse(selector);
        if r.is_err() {
            self.unsupported_selectors
                .borrow_mut()
                .push(selector.to_string());
        }
        self.selector_cache
            .borrow_mut()
            .insert(selector.to_string(), r.clone());
        r
    }

    /// Selectors css-select would refuse that were seen during this scan.
    pub fn unsupported_selectors(&self) -> Vec<String> {
        self.unsupported_selectors.borrow().clone()
    }

    /// css-select `selectAll(selector, nodes)`: every element among `nodes`
    /// and their descendants (document order) matching `selector`, or the first alone; none for an
    /// unsupported selector. `None` if there is not enough `work` for it.
    fn select_in<'a>(&'a self, selector: &str, roots: impl Iterator<Item = NodeRef<'a, Node>>, first: bool, work: Option<&Cell<u64>>) -> Option<Vec<StaticElement<'a>>> {
        let Ok(compiled) = self.compile(selector) else {
            return Some(Vec::new());
        };
        let elements = roots.flat_map(|root| root.descendants()).filter(|n| n.value().is_element()).map(El);
        let found = compiled.query(elements, first, work)?;
        Some(found.into_iter().map(|el| self.wrap(el.0)).collect())
    }

    /// The selectors that the rules of the page will ask for, one for each rule. The first of a kind pays the pairs for all of its kind: of
    /// two rules for the same elements, one without the other can give a color that the page has nowhere. What they set has a budget of
    /// its own, in the cascade, which looks at each rule alone.
    pub(crate) fn expect_page_selectors(&self, selectors: impl Iterator<Item = String>) {
        let mut uses = self.uses.borrow_mut();
        for selector in selectors {
            uses.entry(selector).or_default().0 += 1;
        }
    }

    /// What a selector of the page's own CSS matches: none if it takes too long, and it is not tried again. For the selectors of the
    /// program there is no such limit, and what the page does to its own changes nothing for them. A rule pack has to ask this one too
    /// for a selector that it has from the page.
    pub fn query_page_selector(&self, selector: &str) -> Vec<StaticElement<'_>> {
        if self.given_up.borrow().contains(selector) {
            return Vec::new();
        }
        let (uses, paid) = self.uses.borrow_mut().get_mut(selector).filter(|(left, _)| *left > 0).map_or((1, false), |(left, paid)| {
            *left -= 1;
            (*left + 1, std::mem::replace(paid, true))
        });
        if let Some(answer) = self.answers.borrow().get(selector) {
            return answer.iter().filter_map(|id| self.html.tree.get(*id)).map(|node| self.wrap(node)).collect();
        }
        let Ok(compiled) = self.compile(selector) else {
            return Vec::new();
        };
        let (by_name, all) = self.by_name.get_or_init(|| {
            let (mut by_name, mut all) = (ByName::new(), Elements::default());
            for node in self.root().descendants() {
                let Some(element) = node.value().as_element() else { continue };
                let put = |(ids, pairs): &mut Elements| {
                    ids.push(node.id());
                    *pairs += 1 + element.classes().count() / 8;
                };
                put(&mut all);
                for name in names(element) {
                    put(by_name.entry(name).or_default());
                }
            }
            (by_name, all)
        });
        let before = self.work.get();
        // Most rules of a long style sheet are for some elements and not for the others (impeccable#160).
        let none = Elements::default();
        let (elements, pairs) = compiled.name().map_or(all, |name| by_name.get(&name).unwrap_or(&none));
        if !paid {
            let pairs = pairs.saturating_mul(compiled.looks()).saturating_mul(uses);
            if pairs > self.pairs.get() {
                self.given_up.borrow_mut().insert(selector.to_string());
                return Vec::new();
            }
            self.pairs.set(self.pairs.get() - pairs);
        }
        // One that was asked before and is not kept takes few steps, so there is no limit for it: or it would be there for one rule alone.
        let work = (!paid).then_some(&self.work);
        let Some(found) = compiled.query(elements.iter().filter_map(|id| self.html.tree.get(*id)).map(El), false, work) else {
            self.given_up.borrow_mut().insert(selector.to_string());
            return Vec::new();
        };
        // One that took few steps for what it found is cheap to ask again, and to keep them all could take gigabytes.
        let paid = before - self.work.get();
        if paid > 0 && paid >= 8 * found.len() as u64 {
            self.answers.borrow_mut().insert(selector.to_string(), found.iter().map(|el| el.0.id()).collect());
        }
        found.into_iter().map(|el| self.wrap(el.0)).collect()
    }

    /// JS `document.querySelectorAll(selector)`: `[]` for an unsupported selector.
    pub fn query_selector_all(&self, selector: &str) -> Vec<StaticElement<'_>> {
        self.select_in(selector, self.root().children(), false, None).unwrap_or_default()
    }

    /// The ids of every element matching `selector`, or `None` when the
    /// matcher refuses it. Unlike [`Self::query_selector_all`] a refusal is
    /// not recorded for the parity report: the side-accent fail-safe probes
    /// selectors the page never asked the matcher about.
    pub fn select_ids_quiet(&self, selector: &str) -> Option<Vec<NodeId>> {
        Selector::parse(selector).ok()?;
        // It is one of the page, so it is asked within the limits of those.
        Some(self.query_page_selector(selector).iter().map(|el| el.id()).collect())
    }

    /// The ids among `candidates` whose element matches `selector`, parsed
    /// quietly like [`Self::select_ids_quiet`]; `None` when the matcher
    /// refuses it. For a selector tested against a handful of elements
    /// rather than the whole document.
    pub fn matching_ids_quiet(&self, selector: &str, candidates: &[NodeId]) -> Option<Vec<NodeId>> {
        let sel = Selector::parse(selector).ok()?;
        Some(
            candidates
                .iter()
                .copied()
                .filter(|id| {
                    self.element(*id)
                        .is_some_and(|el| sel.matches(&El(el.node)))
                })
                .collect(),
        )
    }

    /// JS `document.querySelector(selector)`.
    pub fn query_selector(&self, selector: &str) -> Option<StaticElement<'_>> {
        self.select_in(selector, self.root().children(), true, None)?.pop()
    }

    /// JS `document.documentElement`.
    pub fn document_element(&self) -> Option<StaticElement<'_>> {
        self.query_selector("html")
    }

    /// JS `document.body`.
    pub fn body(&self) -> Option<StaticElement<'_>> {
        self.query_selector("body")
    }

    /// Every element node in document order (JS `selectAll('*', root.children)`).
    pub fn all_elements(&self) -> Vec<StaticElement<'_>> {
        self.root()
            .descendants()
            .filter(|n| n.value().is_element())
            .map(|n| self.wrap(n))
            .collect()
    }

    /// Element children of the document root, in order (JS `root.children`
    /// filtered to tags).
    pub fn root_elements(&self) -> Vec<StaticElement<'_>> {
        self.root()
            .children()
            .filter(|n| n.value().is_element())
            .map(|n| self.wrap(n))
            .collect()
    }

    // ── cascade attachments ─────────────────────────────────────────────

    pub fn set_style(&mut self, node: NodeId, style: StyleValues) {
        *self.from_above.get_mut() = Default::default();
        self.trapped = OnceCell::new();
        self.kept = RefCell::default();
        self.labels = Default::default();
        self.styles.insert(node, style);
    }
    /// JS `getStyle(el)`: the computed style, or the default style for a
    /// node the cascade never visited.
    pub fn get_style(&self, node: NodeId) -> &StyleValues {
        self.styles.get(&node).unwrap_or_else(|| default_style())
    }
    pub fn set_hover_style(&mut self, node: NodeId, style: StyleValues) {
        self.hover_styles.insert(node, style);
    }
    pub fn get_hover_style(&self, node: NodeId) -> Option<&StyleValues> {
        self.hover_styles.get(&node)
    }
    pub fn set_placeholder_style(&mut self, node: NodeId, style: StyleValues) {
        self.placeholder_styles.insert(node, style);
    }
    pub fn get_placeholder_style(&self, node: NodeId) -> Option<&StyleValues> {
        self.placeholder_styles.get(&node)
    }
    pub fn set_accent_dash_pseudo(&mut self, node: NodeId) {
        self.accent_dash.insert(node);
    }
    pub fn has_accent_dash_pseudo(&self, node: NodeId) -> bool {
        self.accent_dash.contains(&node)
    }
    pub fn set_pseudo_surface(&mut self, node: NodeId, color: Rgba) {
        self.pseudo_surface.insert(node, color);
    }
    pub fn get_pseudo_surface(&self, node: NodeId) -> Option<Rgba> {
        self.pseudo_surface.get(&node).copied()
    }
    /// Mark a node whose `::before` or `::after` is stretched over it and
    /// paints a raster image: a hero photo drawn by a pseudo-element.
    pub fn set_pseudo_picture(&mut self, node: NodeId) {
        self.pseudo_picture.insert(node);
    }
    /// Mark a node whose `::before` or `::after` is stretched over it and
    /// paints anything at all (a translucent fill, a gradient), even one too
    /// faint or too varied to be read as a surface. The sampled-contrast
    /// walk stops at such a node.
    pub fn set_pseudo_overlay(&mut self, node: NodeId) {
        self.pseudo_overlay.insert(node);
    }
    pub fn has_pseudo_overlay(&self, node: NodeId) -> bool {
        self.pseudo_overlay.contains(&node)
    }
    pub fn has_pseudo_picture(&self, node: NodeId) -> bool {
        self.pseudo_picture.contains(&node)
    }
    /// Record that an applied declaration gave `node` a border radius.
    pub fn set_radius_declared(&mut self, node: NodeId) {
        self.radius_declared.insert(node);
    }
    /// Record that a radius the cascade could not apply may reach `node`.
    pub fn set_radius_unseen(&mut self, node: NodeId) {
        self.radius_unseen.insert(node);
    }
    /// Record that a radius the cascade could not apply names no element it
    /// can find, so no element's corners are known.
    pub fn set_radius_unseen_everywhere(&mut self) {
        self.radius_unseen_everywhere = true;
    }
    /// Record that the page links a stylesheet the engine did not read.
    pub fn set_unread_stylesheet(&mut self) {
        self.unread_stylesheet = true;
    }
}

static DEFAULT_STYLE: once_cell::sync::Lazy<StyleValues> =
    once_cell::sync::Lazy::new(crate::cascade::make_default_style);

/// JS `makeStaticStyle()`: the untouched default style.
pub fn default_style() -> &'static StyleValues {
    &DEFAULT_STYLE
}

/// One entry of JS `childNodes`.
#[derive(Debug, Clone, Copy)]
pub enum ChildNode<'a> {
    /// `nodeType: 3`
    Text(&'a str),
    /// `nodeType: 1` (a `tag`-typed element)
    Element(StaticElement<'a>),
    /// `nodeType: 8` (comment, doctype, script/style element)
    Other,
}

/// JS `StaticElement`: a wrapper over one element node.
#[derive(Clone, Copy)]
pub struct StaticElement<'a> {
    pub doc: &'a StaticDocument,
    pub node: NodeRef<'a, Node>,
}

impl std::fmt::Debug for StaticElement<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<{}>", self.tag_lower())
    }
}

impl PartialEq for StaticElement<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.node.id() == other.node.id()
    }
}
impl Eq for StaticElement<'_> {}

impl std::hash::Hash for StaticElement<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.node.id().hash(state);
    }
}

/// htmlparser2 element type: `script` / `style` are not `tag`.
fn node_is_plain_tag(n: &NodeRef<'_, Node>) -> bool {
    match n.value() {
        Node::Element(e) => {
            let name = e.name.local.as_ref();
            !name.eq_ignore_ascii_case("script") && !name.eq_ignore_ascii_case("style")
        }
        _ => false,
    }
}

impl<'a> StaticElement<'a> {
    pub fn id(&self) -> NodeId {
        self.node.id()
    }

    /// The 1-based source line of this element's start tag, 0 when unknown.
    pub fn source_line(&self) -> f64 {
        self.doc.lines.get(&self.id()).copied().unwrap_or(0) as f64
    }

    fn elem(&self) -> &'a scraper::node::Element {
        self.node.value().as_element().expect("element node")
    }

    /// htmlparser2 `type === 'tag'` (false for `<script>` / `<style>`).
    pub fn is_plain_tag(&self) -> bool {
        node_is_plain_tag(&self.node)
    }

    /// JS `el.tagName.toLowerCase()` (htmlparser2 lowercases tag names).
    pub fn tag_lower(&self) -> String {
        self.elem().name.local.as_ref().to_ascii_lowercase()
    }

    /// JS `el.tagName` (upper-cased).
    pub fn tag_upper(&self) -> String {
        self.elem().name.local.as_ref().to_ascii_uppercase()
    }

    /// JS `getAttribute(name)`: `null` when absent.
    pub fn get_attribute(&self, name: &str) -> Option<&'a str> {
        self.elem().attr(name)
    }

    /// Every attribute as `(name, value)`.
    pub fn attributes(&self) -> impl Iterator<Item = (&'a str, &'a str)> {
        self.elem().attrs()
    }

    /// JS `el.className` (`getAttribute('class') || ''`).
    pub fn class_name(&self) -> &'a str {
        self.get_attribute("class").unwrap_or("")
    }

    /// JS `el.id` (`getAttribute('id') || ''`).
    pub fn id_attr(&self) -> &'a str {
        self.get_attribute("id").unwrap_or("")
    }

    /// JS `parentElement`: the nearest `tag`-typed ancestor.
    pub fn parent_element(&self) -> Option<StaticElement<'a>> {
        let mut cur = self.node.parent();
        while let Some(n) = cur {
            if node_is_plain_tag(&n) {
                return Some(self.doc.wrap(n));
            }
            if n.value().is_document() {
                return None;
            }
            cur = n.parent();
        }
        None
    }

    /// JS `previousElementSibling`: the nearest preceding `tag`-typed sibling.
    pub fn previous_element_sibling(&self) -> Option<StaticElement<'a>> {
        self.node
            .prev_siblings()
            .find(node_is_plain_tag)
            .map(|n| self.doc.wrap(n))
    }

    /// JS `nextElementSibling`: the nearest following `tag`-typed sibling.
    pub fn next_element_sibling(&self) -> Option<StaticElement<'a>> {
        self.node
            .next_siblings()
            .find(node_is_plain_tag)
            .map(|n| self.doc.wrap(n))
    }

    /// The answer to `ask`, which depends on this element alone: each text in a box asks the same of it.
    pub(crate) fn kept(&self, what: &'static str, ask: impl FnOnce() -> bool) -> bool {
        let key = (self.id(), what);
        if let Some(known) = self.doc.kept.borrow().get(&key) {
            return *known;
        }
        let answer = ask();
        self.doc.kept.borrow_mut().insert(key, answer);
        answer
    }

    /// JS `firstElementChild`: the first `tag`-typed child node, read without
    /// collecting the rest.
    pub fn first_element_child(&self) -> Option<StaticElement<'a>> {
        self.node
            .children()
            .find(node_is_plain_tag)
            .map(|n| self.doc.wrap(n))
    }

    /// JS `children`: `tag`-typed child nodes.
    pub fn children(&self) -> Vec<StaticElement<'a>> {
        self.node
            .children()
            .filter(node_is_plain_tag)
            .map(|n| self.doc.wrap(n))
            .collect()
    }

    /// JS `childNodes`.
    pub fn child_nodes(&self) -> Vec<ChildNode<'a>> {
        self.node
            .children()
            .map(|n| match n.value() {
                Node::Text(t) => ChildNode::Text(&t.text),
                Node::Element(_) if node_is_plain_tag(&n) => ChildNode::Element(self.doc.wrap(n)),
                _ => ChildNode::Other,
            })
            .collect()
    }

    /// The concatenated direct text-node content (`childNodes` of type 3).
    pub fn direct_text(&self) -> String {
        let mut s = String::new();
        for c in self.node.children() {
            if let Node::Text(t) = c.value() {
                s.push_str(&t.text);
            }
        }
        s
    }

    /// Whether any direct text node's trimmed length exceeds `min_len`
    /// (JS `childNodes.some(n => n.nodeType === 3 && n.textContent.trim().length > min_len)`).
    pub fn has_direct_text_longer_than(&self, min_len: usize) -> bool {
        self.node.children().any(|c| match c.value() {
            Node::Text(t) => {
                impeccable_core::js_ext_b::utf16_len(impeccable_core::js::trim(&t.text)) > min_len
            }
            _ => false,
        })
    }

    /// JS `textContent` (domutils): all descendant text, including
    /// `<script>` / `<style>` payloads, excluding comments.
    pub fn text_content(&self) -> String {
        let mut s = String::new();
        for n in self.node.descendants().skip(1) {
            if let Node::Text(t) = n.value() {
                s.push_str(&t.text);
            }
        }
        s
    }

    /// `text_content` without descending into `<template>` elements: a
    /// template's content is never laid out (#1693).
    pub fn text_content_outside_templates(&self) -> String {
        fn walk(n: NodeRef<'_, Node>, s: &mut String) {
            for c in n.children() {
                match c.value() {
                    Node::Text(t) => s.push_str(&t.text),
                    Node::Element(e) if e.name.local.as_ref() == "template" => {}
                    _ => walk(c, s),
                }
            }
        }
        let mut s = String::new();
        walk(self.node, &mut s);
        s
    }

    /// JS `el.querySelectorAll(selector)`: `[]` for an unsupported selector.
    pub fn query_selector_all(&self, selector: &str) -> Vec<StaticElement<'a>> {
        self.doc.select_in(selector, self.node.children(), false, None).unwrap_or_default()
    }

    /// JS `el.querySelector(selector)`.
    pub fn query_selector(&self, selector: &str) -> Option<StaticElement<'a>> {
        self.doc.select_in(selector, self.node.children(), true, None)?.pop()
    }

    /// JS `closest(selector)`: self-or-ancestor walk over `tag`-typed nodes;
    /// `null` for an unsupported selector or when `self` is script/style.
    pub fn closest(&self, selector: &str) -> Option<StaticElement<'a>> {
        let sel = self.doc.compile(selector).ok()?;
        let mut all = self.doc.closest.borrow_mut();
        if !all.contains_key(selector) {
            all.insert(selector.to_string(), HashMap::new());
        }
        let kept = all.get_mut(selector)?;
        let mut below: Vec<NodeId> = Vec::new();
        let mut cur = Some(*self);
        let mut found = None;
        while let Some(el) = cur {
            if let Some(known) = kept.get(&el.id()) {
                found = *known;
                break;
            }
            below.push(el.id());
            if !el.is_plain_tag() {
                break;
            }
            if sel.matches(&El(el.node)) {
                found = Some(el.id());
                break;
            }
            cur = el.parent_element();
        }
        kept.extend(below.into_iter().map(|id| (id, found)));
        self.doc.element(found?)
    }

    /// JS `contains(other)`: `other` is `self` or a descendant.
    pub fn contains(&self, other: &StaticElement<'_>) -> bool {
        let mut cur = Some(other.node);
        while let Some(n) = cur {
            if n.id() == self.node.id() {
                return true;
            }
            cur = n.parent();
        }
        false
    }

    /// The computed style (default when the cascade skipped this node).
    pub fn style(&self) -> &'a StyleValues {
        self.doc.get_style(self.node.id())
    }

    /// Whether an applied declaration gave this element a border radius.
    pub fn radius_declared(&self) -> bool {
        self.doc.radius_declared.contains(&self.node.id())
    }

    /// Whether a radius the cascade could not apply may reach this element.
    pub fn radius_unseen(&self) -> bool {
        self.doc.radius_unseen_everywhere || self.doc.radius_unseen.contains(&self.node.id())
    }

    /// Whether the page links a stylesheet the engine did not read.
    pub fn page_has_unread_stylesheet(&self) -> bool {
        self.doc.unread_stylesheet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_style_are_not_tags() {
        let doc = StaticDocument::parse(
            "<html><body><style>p{}</style><h1>Hi</h1><script>x</script><div><template><p>t</p></template></div></body></html>",
        );
        let h1 = doc.query_selector("h1").unwrap();
        assert!(h1.previous_element_sibling().is_none());
        let body = doc.body().unwrap();
        assert_eq!(body.children().len(), 2);
        assert_eq!(body.child_nodes().len(), 4);
        assert!(body.text_content().contains("p{}"));
        let style = doc.query_selector("style").unwrap();
        assert!(style.closest("body").is_none());
        assert!(h1.closest("body").is_some());
        assert_eq!(doc.query_selector_all("template p").len(), 1);
        // No `<head>` in the source: the synthesized one is unwrapped.
        assert_eq!(doc.query_selector_all("*").len(), 8);
        assert!(doc.query_selector_all("p:focus").is_empty());
        assert_eq!(doc.unsupported_selectors(), vec!["p:focus".to_string()]);
    }

    #[test]
    fn fragments_keep_top_level_shape() {
        let doc = StaticDocument::parse("<style>x{}</style><div class=a>one</div><p>two</p>");
        let tags: Vec<String> = doc.all_elements().iter().map(|e| e.tag_lower()).collect();
        assert_eq!(tags, vec!["style", "div", "p"]);
        assert_eq!(doc.query_selector_all(":root").len(), 3);
        assert!(doc.document_element().is_none());
        assert!(doc.body().is_none());
        let full = StaticDocument::parse("<!-- <html> --><html><body><p>x</p></body></html>");
        let tags: Vec<String> = full.all_elements().iter().map(|e| e.tag_lower()).collect();
        assert_eq!(tags, vec!["html", "body", "p"]);
    }

    /// impeccable#153. `<html>`, `<body>` and the `<span>`s are the first levels. Chromium 156 builds the same trees from these pages.
    #[test]
    fn what_is_too_deep_goes_beside_its_parent() {
        let parse = |spans: usize| {
            let open = "<span>".repeat(spans);
            StaticDocument::parse(&format!("<!doctype html><html><body>{open}before<b>one<i>two<u>three</u></i></b>after<s>four</s></body></html>"))
        };
        let level = |el: &StaticElement<'_>| std::iter::successors(Some(*el), |el| el.parent_element()).count();
        let last = |doc: &StaticDocument| -> Vec<(String, usize, String)> {
            let all = doc.query_selector_all("*");
            all[all.len() - 5..].iter().map(|el| (el.tag_lower(), level(el), el.direct_text())).collect()
        };
        let row = |tag: &str, level: usize, text: &str| (tag.to_string(), level, text.to_string());
        let max = MAX_DEPTH;
        // Just deep enough: `<u>` is on the last level.
        assert_eq!(
            last(&parse(max - 5)),
            [row("span", max - 3, "beforeafter"), row("b", max - 2, "one"), row("i", max - 1, "two"), row("u", max, "three"), row("s", max - 2, "four")]
        );
        // `<i>` stays in `<b>`, and `<u>` goes beside it.
        assert_eq!(
            last(&parse(max - 4)),
            [row("span", max - 2, "beforeafter"), row("b", max - 1, "one"), row("i", max, "two"), row("u", max, "three"), row("s", max - 1, "four")]
        );
        // The last `<span>` is on the last level: all go beside it, in the order they had. Its text stays.
        let doc = parse(max - 2);
        assert_eq!(
            last(&doc),
            [row("span", max, "beforeafter"), row("b", max, "one"), row("i", max, "two"), row("u", max, "three"), row("s", max, "four")]
        );
        assert_eq!(doc.query_selector_all("*").len(), max + 4);
        // More of them than levels are left.
        let doc = parse(3 * max);
        assert_eq!(doc.query_selector_all("*").len(), 3 * max + 6);
        assert_eq!(doc.query_selector_all("*").iter().map(level).max(), Some(max));
        assert_eq!(doc.body().unwrap().text_content(), "beforeafteronetwothreefour");
    }

    /// impeccable#160: a selector of the page is asked only for the elements that have its name, and finds the same ones.
    #[test]
    fn a_selector_is_asked_for_the_elements_of_its_name() {
        let doc = StaticDocument::parse("<body><P class='a b a' id=x>1<svg><linearGradient class=B></svg><i class=b></i><p id=X class='c'><b></b><p>");
        let start = doc.pairs.get();
        for (selector, pairs) in [
            (".a", 1), (".b", 2), (".B", 1), ("#x", 1), ("#X", 1), ("p", 3), ("P", 3), ("LINEARGRADIENT", 1), ("p.b", 2), ("p#x.b:not(.c)", 2), ("body > .b", 2),
            ("p b", 1), (":is(p) b", 1), (".none", 0), ("none", 0), ("*", 8), (":not(p)", 8), ("[id]", 8), (":is(.a)", 8), ("p, .b", 16), ("|p", 3), ("p:has(b)", 6), (":not(.q):not(.r):not(.s):not(.t)", 32),
        ] {
            let before = doc.pairs.get();
            let ids = |found: Vec<StaticElement>| found.iter().map(|el| el.id()).collect::<Vec<_>>();
            assert_eq!(ids(doc.query_page_selector(selector)), ids(doc.query_selector_all(selector)), "{selector}");
            assert_eq!(before - doc.pairs.get(), pairs, "{selector}");
        }
        assert!(start > MAX_PAIRS + 2_000 && doc.given_up.borrow().is_empty());
        doc.pairs.set(7);
        assert!(doc.query_page_selector("*").is_empty() && doc.given_up.borrow().contains("*"));
        assert_eq!((doc.query_page_selector("p").len(), doc.pairs.get()), (3, 4));
        // Many classes take more.
        let wide = StaticDocument::parse("<body><p class='a b c d e f g h'><p class='a b c d e f g'>");
        let start = wide.pairs.get();
        assert_eq!((wide.query_page_selector(".a").len(), start - wide.pairs.get()), (2, 3));
        assert_eq!((wide.query_page_selector("*").len(), start - wide.pairs.get()), (3, 7));
        // The first one pays for all that are expected, and what comes after them pays again.
        doc.expect_page_selectors(["p", ".b", ".b", ".b"].map(String::from).into_iter());
        doc.pairs.set(100);
        let left = |selector: &str| (doc.query_page_selector(selector).len(), doc.pairs.get());
        assert_eq!([left(".b"), left("p"), left(".b"), left(".b"), left(".b")], [(2, 94), (3, 91), (2, 91), (2, 91), (2, 89)]);
    }

    /// The second rule of a selector counts as the first did, also where the steps are used up between them.
    #[test]
    fn a_second_rule_of_a_selector_needs_no_steps() {
        let doc = StaticDocument::parse(&format!("<nav>{}{}", "<div>".repeat(5), "<b></b>".repeat(100)));
        doc.expect_page_selectors(["nav b", "nav b"].map(String::from).into_iter());
        let all = doc.work.get();
        assert_eq!(doc.query_page_selector("nav b").len(), 100);
        assert!(doc.work.get() < all && !doc.answers.borrow().contains_key("nav b"), "some steps, and too few to be kept");
        doc.work.set(0);
        assert_eq!(doc.query_page_selector("nav b").len(), 100);
    }

    #[test]
    fn each_kind_of_rule_pays_with_its_host() {
        for other in ["p:hover{color:#000000}", "p::placeholder{color:#000000}", "p::before{width:40px;height:3px;background:red}"] {
            for (pairs, given_up) in [(6, false), (5, true)] {
                let mut doc = StaticDocument::parse("<body><p>a<p>b<p>c");
                doc.pairs.set(pairs);
                crate::cascade::build_static_style_map(&mut doc, &format!("p{{color:#ffffff}}{other}"), None, "x.html");
                let white = css_color(&doc.query_selector_all("p")[0].style()["color"]) == css_color("#ffffff");
                assert_eq!((doc.given_up.borrow().contains("p"), white), (given_up, !given_up), "{other} {pairs}");
            }
        }
    }

    /// impeccable#163: nobody knows which elements have the radius of such a rule.
    #[test]
    fn a_radius_of_a_selector_that_is_given_up_is_not_seen() {
        for (pairs, rule, unseen) in [(3, "p{border-radius:9px}", false), (2, "p{border-radius:9px}", true), (2, "p{margin:9px}", false)] {
            let mut doc = StaticDocument::parse("<body><p>a<p>b<p>c");
            doc.pairs.set(pairs);
            crate::cascade::build_static_style_map(&mut doc, rule, None, "x.html");
            assert_eq!(doc.query_selector_all("p")[0].radius_unseen(), unseen, "{pairs} {rule}");
        }
    }

    /// Of two rules for the same elements both count or none, also where others between them take all that is left.
    #[test]
    fn the_rules_of_one_selector_stay_together() {
        for (pairs, colors) in [(6, ["rgb(255, 255, 255)", "rgb(0, 0, 0)"]), (5, ["", ""])] {
            let mut doc = StaticDocument::parse("<body><p>a<p>b<p>c");
            doc.pairs.set(pairs);
            let css = format!("p{{color:#ffffff}}{}p{{background-color:#000000}}", "body{margin:1px}".repeat(3) + &"*{color:red}".repeat(10));
            crate::cascade::build_static_style_map(&mut doc, &css, None, "x.html");
            let style = doc.query_selector_all("p")[0].style().clone();
            let plain = StaticDocument::parse("<p>").query_selector_all("p")[0].style().clone();
            let is = |prop: &str, color: &str| if color.is_empty() { style[prop] == plain[prop] } else { css_color(&style[prop]) == css_color(color) };
            assert!(is("color", colors[0]) && is("backgroundColor", colors[1]), "{pairs}: {} on {}", style["color"], style["backgroundColor"]);
            assert_eq!((doc.given_up.borrow().contains("*"), doc.given_up.borrow().contains("p")), (true, pairs == 5));
        }
    }

    fn css_color(text: &str) -> Option<(f64, f64, f64)> {
        impeccable_core::color::parse_any_color(Some(text)).map(|color| (color.r, color.g, color.b))
    }

    /// impeccable#159: a page cannot take a selector from the program by spending the budget.
    #[test]
    fn a_selector_that_the_page_gives_up_still_works_for_the_program() {
        let attributes: String = (0..8_000).map(|i| format!(" a{i}")).collect();
        let doc = StaticDocument::parse(&format!("<html{attributes}><body><p aria-hidden=true><b>x</b></p></body></html>"));
        let hidden = "[aria-hidden=\"true\"]";
        assert_eq!((doc.query_page_selector(hidden).len(), doc.given_up.borrow().len()), (1, 0));
        assert!(doc.work.get() > MAX_WORK + 3_000_000, "a long page has more");
        // With its answer kept it would need none.
        doc.answers.borrow_mut().clear();
        doc.work.set(0);
        for _ in 0..2 {
            assert_eq!((doc.query_page_selector(hidden).len(), doc.given_up.borrow().len()), (0, 1));
        }
        assert!(doc.query_selector_all(hidden).len() == 1 && doc.query_selector(hidden).is_some());
        let html = doc.document_element().unwrap();
        assert!(html.query_selector_all(hidden).len() == 1 && html.query_selector(hidden).is_some());
        assert!(doc.query_selector("b").unwrap().closest(hidden).is_some());
        doc.work.set(MAX_WORK);
        assert!(doc.query_page_selector(hidden).is_empty(), "it is not tried again");
        assert_eq!(doc.query_page_selector("b").len(), 1);
        // One that was slow is paid for once.
        let doc = StaticDocument::parse(&format!("<b></b>{}", "<i></i>".repeat(1_000)));
        let ask = || doc.query_page_selector("b ~ i").iter().map(|el| el.id()).collect::<Vec<_>>();
        let (all, first, left) = (doc.work.get(), ask(), doc.work.get());
        assert!(first.len() == 1_000 && left < all && ask() == first && doc.work.get() == left);
    }
}
