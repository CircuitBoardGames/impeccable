//! [`Dom`] over a serialized page snapshot.
//!
//! The in-page bundle measures the live DOM through the JS probe
//! (`10-probe.js` → `crates/wasm/src/js_dom.rs`). Where WebAssembly cannot
//! run next to the page — the Chrome extension on a strict-CSP site — the
//! measurement happens in the content-script world (`15-snapshot.js`,
//! measurement only), travels as JSON to wherever the wasm core does run
//! (the extension's offscreen document), and this type answers every
//! [`Dom`] question from it. Same rules, same core, one more probe.
//!
//! What the snapshot carries is exactly what the probe surface reads: the
//! element tree in document order (child nodes with their text, so
//! `textContent` and the direct text nodes come out byte-equal), attributes,
//! the computed-style properties the rules read (`STYLE_PROPS`, interned
//! values), `::before` / `::after` styles where `content` is set,
//! `::placeholder` `color` on text controls, bounding rects, the
//! client/scroll/offset metrics, `checkVisibility`, direct-text
//! rects, viewport and scroll, hostname, quirks mode, `body.innerText`, the
//! `@keyframes` rules, the document HTML for the regex pass, and the media
//! intrinsics the visual-contrast path needs.
//!
//! Two things a snapshot cannot answer up front:
//!
//! - **hit tests** (`elementFromPoint` / `elementsFromPoint`): the points
//!   are decided by the rules. A miss records the point in
//!   [`SnapshotDom::take_needs`] and answers "nothing there"; the caller
//!   answers the points from the live page ([`SnapshotDom::add_facts`]) and
//!   re-runs. Runs are deterministic, so the fixpoint is reached in a round
//!   or two (the text-occlusion grid asks all its points in one pass).
//! - **selectors**: `matches` / `closest` / `querySelector*` run through
//!   [`super::selector`] (the `selectors` crate over the snapshot), which
//!   observes Chrome's parse and match surface.
//!
//! Unknown computed-style properties (a rule reading a property the capture
//! did not record) answer `""` and are counted in
//! [`SnapshotDom::unknown_style_props`], so a parity run can prove the
//! property list complete.

use super::dom::{Dom, ElId, KeyframeFrame, Rect, SelectorError};

use super::selector::Selector;

use serde::{Deserialize, Serialize};

use std::cell::RefCell;

use std::collections::{HashMap, HashSet};

pub const NS_XHTML: &str = "http://www.w3.org/1999/xhtml";

pub const NS_SVG: &str = "http://www.w3.org/2000/svg";

pub const NS_MATHML: &str = "http://www.w3.org/1998/Math/MathML";

/// The computed-style properties the browser rules read (`getComputedStyle`
/// spellings as the rules pass them). The capture reads exactly this list
/// per element; the order is the column order of `SnapNode::style`. Keep in
/// sync with `STYLE_PROPS` in `browser-bundle/15-snapshot.js` (the build
/// checks the two lists agree).
pub const STYLE_PROPS: &[&str] = &[
    "animationIterationCount",
    "animationName",
    "animationTimingFunction",
    "backdropFilter",
    "background",
    "backgroundClip",
    "backgroundColor",
    "backgroundImage",
    "backgroundPosition",
    "backgroundSize",
    "blockSize",
    "borderBottomColor",
    "borderBottomWidth",
    "borderBottomStyle",
    "borderLeftColor",
    "borderLeftWidth",
    "borderLeftStyle",
    "borderRadius",
    "borderRightColor",
    "borderRightWidth",
    "borderRightStyle",
    "borderTopColor",
    "borderTopWidth",
    "borderTopStyle",
    "bottom",
    "boxShadow",
    "clip",
    "clip-path",
    "clipPath",
    "color",
    "content",
    "contentVisibility",
    "cssFloat",
    "display",
    "filter",
    "float",
    "fontFamily",
    "fontSize",
    "fontStyle",
    "fontVariant",
    "fontVariantCaps",
    "fontWeight",
    "height",
    "hyphens",
    "inlineSize",
    "inset",
    "insetBlock",
    "insetBlockEnd",
    "insetBlockStart",
    "insetInline",
    "insetInlineEnd",
    "insetInlineStart",
    "left",
    "letterSpacing",
    "lineHeight",
    "marginBottom",
    "marginLeft",
    "marginRight",
    "marginTop",
    "maxHeight",
    "maxWidth",
    "minHeight",
    "minWidth",
    "mixBlendMode",
    "objectFit",
    "objectPosition",
    "opacity",
    "outline",
    "outlineColor",
    "outlineOffset",
    "outlineStyle",
    "outlineWidth",
    "overflow",
    "overflowX",
    "overflowY",
    "paddingBottom",
    "paddingLeft",
    "paddingRight",
    "paddingTop",
    "pointerEvents",
    "position",
    "right",
    "textAlign",
    "textDecoration",
    "textDecorationLine",
    "textIndent",
    "textOverflow",
    "textShadow",
    "textTransform",
    "top",
    "transform",
    "transitionDuration",
    "transitionProperty",
    "transitionTimingFunction",
    "verticalAlign",
    "visibility",
    "webkitBackgroundClip",
    "webkitClipPath",
    "webkitHyphens",
    "webkitTextFillColor",
    "whiteSpace",
    "width",
    "wordBreak",
    "zIndex",
];

/// The `::before` / `::after` properties the rules read, recorded for
/// pseudo-elements whose `content` is not `none` / empty (every rule gates
/// on that first). Keep in sync with `PSEUDO_PROPS` in `15-snapshot.js`.
pub const PSEUDO_PROPS: &[&str] = &[
    "content",
    "position",
    "opacity",
    "display",
    "width",
    "height",
    "top",
    "right",
    "bottom",
    "left",
    "backgroundColor",
    "backgroundImage",
    "background",
    "borderRadius",
    "transform",
    "visibility",
];

/// One child of an element: an element (by id) or a text node's data.
/// `CData` counts toward `textContent` but is not a `nodeType === 3` node.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ChildNode {
    El(u32),
    Text(String),
    CData(Vec<String>),
}

/// Media intrinsics for `<img>` / `<video>` / `<canvas>` (visual contrast).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, Serialize)]
pub struct MediaInfo {
    /// `naturalWidth` / `naturalHeight` (img).
    #[serde(default)]
    pub nw: f64,
    #[serde(default)]
    pub nh: f64,
    /// `videoWidth` / `videoHeight` (video).
    #[serde(default)]
    pub vw: f64,
    #[serde(default)]
    pub vh: f64,
    /// `width` / `height` IDL attributes.
    #[serde(default)]
    pub w: f64,
    #[serde(default)]
    pub h: f64,
    /// `currentSrc`, `src`.
    #[serde(default)]
    pub cur: String,
    #[serde(default)]
    pub src: String,
}

/// One element as captured. Field names are one letter on the wire to keep
/// multi-thousand-element snapshots small.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SnapNode {
    /// `tagName`.
    #[serde(rename = "t")]
    pub tag: String,
    /// Namespace: 0 xhtml, 1 svg, 2 mathml, 3 other (`nsUri` then set).
    #[serde(rename = "n", default)]
    pub ns: u8,
    #[serde(rename = "nu", default)]
    pub ns_uri: Option<String>,
    #[serde(rename = "p", default)]
    pub parent: Option<u32>,
    /// `childNodes` in order (elements by id, text by data).
    #[serde(rename = "c", default)]
    pub child_nodes: Vec<ChildNode>,
    /// Element children in order (derived from `child_nodes` on load).
    #[serde(skip)]
    pub children: Vec<u32>,
    #[serde(skip)]
    pub index_in_parent: usize,
    /// `[name, value]` per attribute (`getAttributeNames` order).
    #[serde(rename = "a", default)]
    pub attrs: Vec<(String, String)>,
    /// Computed style: value index per `STYLE_PROPS` column.
    #[serde(rename = "s", default)]
    pub style: Vec<u32>,
    /// `::before` values per `PSEUDO_PROPS` when its `content` is set.
    #[serde(rename = "b", default)]
    pub before: Option<Vec<u32>>,
    #[serde(rename = "f", default)]
    pub after: Option<Vec<u32>>,
    /// Interned `getComputedStyle(el, '::placeholder').color` when the
    /// element has a non-empty `placeholder` attribute.
    #[serde(rename = "ph", default)]
    pub placeholder_color: Option<u32>,
    /// `getBoundingClientRect` as `[x, y, width, height]`; `None` when the
    /// element has no such method.
    #[serde(rename = "r", default)]
    pub rect: Option<[f64; 4]>,
    /// `[clientWidth, clientHeight, clientLeft, scrollWidth, scrollLeft,
    /// offsetWidth, offsetHeight]` (`null` → NaN, as `undefined` crosses
    /// into a wasm f64).
    #[serde(rename = "m", default)]
    pub metrics: Vec<Option<f64>>,
    /// `checkVisibility`: 1 / 0, `-1` when the method is missing.
    #[serde(rename = "v", default = "minus_one")]
    pub visibility: i8,
    /// `getDirectTextRect` as `[x, y, width, height]`.
    #[serde(rename = "d", default)]
    pub direct_text_rect: Option<[f64; 4]>,
    /// The client rects of the element's OWN direct text, unmerged, each
    /// `[x, y, width, height]` — `direct_text_rect` before it was merged into
    /// a union. Own and not the subtree's: an element's rendered lines are
    /// assembled from these across its descendants
    /// ([`SnapshotDom::text_line_rects`]), so a line that rendered is
    /// recorded once rather than once per ancestor. Empty is "no rendered
    /// text", not "not recorded" — [`Snapshot::text_lines`] is what says a
    /// capture recorded them at all.
    #[serde(rename = "dl", default, skip_serializing_if = "Vec::is_empty")]
    pub text_rects: Vec<[f64; 4]>,
    #[serde(rename = "e", default)]
    pub content_editable: bool,
    #[serde(rename = "h", default)]
    pub hidden: bool,
    /// `typeof el.id !== 'string'` (a form control named `id`).
    #[serde(rename = "i", default)]
    pub id_shadowed: bool,
    /// `typeof el.className !== 'string'` (SVGAnimatedString).
    #[serde(rename = "k", default)]
    pub class_not_string: bool,
    /// Pseudo-class states the element matched at capture time.
    #[serde(rename = "st", default)]
    pub states: Vec<String>,
    #[serde(rename = "md", default)]
    pub media: Option<MediaInfo>,
}

fn minus_one() -> i8 {
    -1
}

/// What an id outside `1..=els.len()` reads as: an element with nothing on
/// it, no parent and no children.
static NO_NODE: SnapNode = SnapNode {
    tag: String::new(),
    ns: 0,
    ns_uri: None,
    parent: None,
    child_nodes: Vec::new(),
    children: Vec::new(),
    index_in_parent: 0,
    attrs: Vec::new(),
    style: Vec::new(),
    before: None,
    after: None,
    placeholder_color: None,
    rect: None,
    metrics: Vec::new(),
    visibility: -1,
    direct_text_rect: None,
    text_rects: Vec::new(),
    content_editable: false,
    hidden: false,
    id_shadowed: false,
    class_not_string: false,
    states: Vec::new(),
    media: None,
};

/// A recorded hit test: `elementFromPoint` (`top`) and `elementsFromPoint`
/// (`stack`) at `(x, y)`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct HitTest {
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub top: u32,
    #[serde(default)]
    pub stack: Vec<u32>,
}

/// Facts a run asked for and the page must supply.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
pub struct Needs {
    /// `[x, y]` points to hit-test.
    #[serde(default, rename = "hitTests")]
    pub hit_tests: Vec<[f64; 2]>,
}

impl Needs {
    pub fn is_empty(&self) -> bool {
        self.hit_tests.is_empty()
    }
}

/// Facts supplied in answer to [`Needs`] (also accepted inline in the
/// snapshot as `hits`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Facts {
    #[serde(default)]
    pub hits: Vec<HitTest>,
}

/// One `@keyframes` rule: `[name, frames]`, each frame a list of `[prop, value]`.
pub type Keyframes = (String, Vec<Vec<(String, String)>>);

/// The serialized page.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Snapshot {
    #[serde(default)]
    pub v: u32,
    #[serde(default)]
    pub hostname: String,
    /// `document.compatMode === 'BackCompat'`.
    #[serde(default)]
    pub quirks: bool,
    #[serde(rename = "innerWidth", default)]
    pub inner_width: f64,
    #[serde(rename = "innerHeight", default)]
    pub inner_height: f64,
    #[serde(rename = "scrollX", default)]
    pub scroll_x: f64,
    #[serde(rename = "scrollY", default)]
    pub scroll_y: f64,
    /// `document_html_for_patterns`.
    #[serde(default)]
    pub html: String,
    /// `[name, frames]` in stylesheet order (first rule per name wins).
    #[serde(default)]
    pub keyframes: Vec<Keyframes>,
    /// `__snapLinkedStylesheetText()`: the readable linked-stylesheet corpus
    /// (#709). Absent in captures older than that change.
    #[serde(rename = "linkedCss", default)]
    pub linked_css: String,
    /// The property columns of `SnapNode::style` (normally `STYLE_PROPS`;
    /// carried so an older capture stays readable).
    #[serde(rename = "styleProps", default)]
    pub style_props: Vec<String>,
    #[serde(rename = "pseudoProps", default)]
    pub pseudo_props: Vec<String>,
    /// Interned style values.
    #[serde(default)]
    pub strings: Vec<String>,
    /// Elements in document order; element id = index + 1.
    #[serde(default)]
    pub els: Vec<SnapNode>,
    #[serde(rename = "documentElement", default)]
    pub document_element: Option<u32>,
    #[serde(default)]
    pub body: Option<u32>,
    #[serde(rename = "bodyInnerText", default)]
    pub body_inner_text: Option<String>,
    /// Whether this capture recorded the rects of each element's rendered
    /// text (`SnapNode::text_rects`). False in captures older than that
    /// change, where the union in `d` is all there is: a rule that needs the
    /// lines stands down rather than inventing them from the union.
    #[serde(rename = "textLines", default)]
    pub text_lines: bool,
    #[serde(default)]
    pub hits: Vec<HitTest>,
    /// Derived on load: column index per style property name.
    #[serde(skip)]
    style_index: HashMap<String, usize>,
    #[serde(skip)]
    pseudo_index: HashMap<String, usize>,
}

impl Snapshot {
    /// Parse and index a snapshot.
    pub fn from_json(json: &str) -> Result<Snapshot, serde_json::Error> {
        let mut s: Snapshot = serde_json::from_str(json)?;
        s.finish();
        Ok(s)
    }

    /// Derive the indexes (children lists, sibling positions, column maps).
    ///
    /// The id graph comes from JSON a page can forge, so it is rebuilt here
    /// as a forest and nothing downstream has to distrust it. An element
    /// child id that names no element, the element itself, or
    /// `documentElement` is dropped from `child_nodes`. An element listed by
    /// more than one parent keeps the first listing in document order. A loop
    /// of parent links that never reaches a root is cut where the walk below
    /// first meets it. `parent` is derived from the kept listings; an element
    /// that no child list names keeps the wire's `p` (as the loader before
    /// this one did) when that names another element, the element is not
    /// `documentElement`, and the link closes no loop, and drops it
    /// otherwise. An element deeper than [`MAX_DEPTH`] is cut off, with all in
    /// it. A `documentElement` or `body` that names no element
    /// reads as absent (hit-test ids are checked as they are added). A
    /// capture of a DOM that Chrome parsed from HTML has none of these, so it loads exactly as before.
    /// A second run on a finished snapshot changes nothing.
    pub fn finish(&mut self) {
        if self.style_props.is_empty() {
            self.style_props = STYLE_PROPS.iter().map(|s| s.to_string()).collect();
        }
        if self.pseudo_props.is_empty() {
            self.pseudo_props = PSEUDO_PROPS.iter().map(|s| s.to_string()).collect();
        }
        self.style_index = self
            .style_props
            .iter()
            .enumerate()
            .map(|(i, p)| (p.clone(), i))
            .collect();
        self.pseudo_index = self
            .pseudo_props
            .iter()
            .enumerate()
            .map(|(i, p)| (p.clone(), i))
            .collect();
        let n = self.els.len();
        let in_range = |id: u32| id != 0 && id as usize <= n;
        self.document_element = self.document_element.filter(|&id| in_range(id));
        self.body = self.body.filter(|&id| in_range(id));

        // The first element to list each id is its parent.
        let mut parent: Vec<Option<u32>> = vec![None; n];
        let mut named = vec![false; n];
        for (i, el) in self.els.iter().enumerate() {
            let me = i as u32 + 1;
            for c in &el.child_nodes {
                if let ChildNode::El(id) = *c {
                    if !in_range(id) {
                        continue;
                    }
                    named[id as usize - 1] = true;
                    if id != me
                        && Some(id) != self.document_element
                        && parent[id as usize - 1].is_none()
                    {
                        parent[id as usize - 1] = Some(me);
                    }
                }
            }
        }
        cut_parent_loops(&mut parent, |_| true);
        // An element no child list names keeps the wire's `p` when it names
        // another element and the element is not `documentElement`. Those
        // links are added to a forest, so a loop now has one of them on it,
        // and that is the link cut.
        let mut from_p = vec![false; n];
        for (i, el) in self.els.iter().enumerate() {
            let me = i as u32 + 1;
            if named[i] || Some(me) == self.document_element {
                continue;
            }
            if let Some(p) = el.parent.filter(|&p| in_range(p) && p != me) {
                parent[i] = Some(p);
                from_p[i] = true;
            }
        }
        cut_parent_loops(&mut parent, |k| from_p[k]);
        cut_deep_chains(&mut parent);
        // Keep each element's listing of exactly the children assigned to it.
        let mut placed = vec![false; n];
        let mut index_in_parent = vec![0; n];
        for (i, el) in self.els.iter_mut().enumerate() {
            let me = Some(i as u32 + 1);
            let mut kids = Vec::new();
            el.child_nodes.retain(|c| match *c {
                ChildNode::El(id) => {
                    let keep =
                        in_range(id) && parent[id as usize - 1] == me && !placed[id as usize - 1];
                    if keep {
                        placed[id as usize - 1] = true;
                        index_in_parent[id as usize - 1] = kids.len();
                        kids.push(id);
                    }
                    keep
                }
                _ => true,
            });
            el.children = kids;
            el.parent = parent[i];
        }
        for (el, pos) in self.els.iter_mut().zip(index_in_parent) {
            el.index_in_parent = pos;
        }
    }

    /// The element `id`; an id outside `1..=len()` (a caller's, or a hit
    /// test's) reads as an empty element rather than panicking.
    #[inline]
    pub fn node(&self, id: u32) -> &SnapNode {
        self.get(id).unwrap_or(&NO_NODE)
    }
    pub fn get(&self, id: u32) -> Option<&SnapNode> {
        (id as usize).checked_sub(1).and_then(|i| self.els.get(i))
    }
    pub fn len(&self) -> usize {
        self.els.len()
    }
    pub fn is_empty(&self) -> bool {
        self.els.is_empty()
    }
    pub fn ns_uri(&self, id: u32) -> &str {
        let n = self.node(id);
        match n.ns {
            0 => NS_XHTML,
            1 => NS_SVG,
            2 => NS_MATHML,
            _ => n.ns_uri.as_deref().unwrap_or(""),
        }
    }
    pub fn attr(&self, id: u32, name: &str) -> Option<String> {
        self.node(id)
            .attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    }
    pub fn previous_element_sibling(&self, id: u32) -> Option<u32> {
        let n = self.node(id);
        let p = self.node(n.parent?);
        if n.index_in_parent == 0 {
            None
        } else {
            p.children.get(n.index_in_parent - 1).copied()
        }
    }
    pub fn next_element_sibling(&self, id: u32) -> Option<u32> {
        let n = self.node(id);
        let p = self.node(n.parent?);
        p.children.get(n.index_in_parent + 1).copied()
    }
    /// The interned style value for `prop`, `None` when the capture did not
    /// record that property.
    pub fn style_value(&self, id: u32, prop: &str) -> Option<&str> {
        let col = *self.style_index.get(prop)?;
        let idx = *self.node(id).style.get(col)? as usize;
        Some(self.strings.get(idx).map(|s| s.as_str()).unwrap_or(""))
    }
    /// Descendant text in document order (`textContent`).
    ///
    /// A loop over an explicit stack rather than recursion: a tree can be
    /// deeper than the call stack. At most `len()` elements are entered.
    fn text_content_into(&self, id: u32, out: &mut String) {
        let mut budget = self.els.len();
        let mut stack = vec![self.node(id).child_nodes.iter()];
        while let Some(level) = stack.last_mut() {
            match level.next() {
                None => {
                    stack.pop();
                }
                Some(ChildNode::Text(t)) => out.push_str(t),
                Some(ChildNode::CData(v)) => {
                    for t in v {
                        out.push_str(t)
                    }
                }
                Some(ChildNode::El(c)) => {
                    if budget > 0 {
                        budget -= 1;
                        stack.push(self.node(*c).child_nodes.iter());
                    }
                }
            }
        }
    }
    /// Preorder document walk from `root` (exclusive) — the order
    /// `querySelectorAll` returns. A loop, not recursion, and it stops after
    /// `len()` elements, which a forest never reaches.
    fn descendants(&self, root: Option<u32>, out: &mut Vec<u32>) {
        let mut stack: Vec<u32> = match root {
            None => self.document_element.into_iter().collect(),
            Some(r) => self.node(r).children.iter().rev().copied().collect(),
        };
        let mut budget = self.els.len();
        while let Some(id) = stack.pop() {
            if budget == 0 {
                break;
            }
            budget -= 1;
            out.push(id);
            stack.extend(self.node(id).children.iter().rev());
        }
    }
    /// `id`, its parent, its parent's parent, ...: empty for an id that names
    /// no element, and at most `len()` steps however `els` was edited.
    pub(crate) fn ancestors_inclusive(&self, id: u32) -> impl Iterator<Item = u32> + '_ {
        std::iter::successors(self.get(id).map(|_| id), |&c| self.node(c).parent)
            .take(self.els.len())
    }
}

/// Cut every loop of parent links (`parent[k]` is the id of element index
/// `k`'s parent). Each element has at most one parent, so a loop is a ring
/// with no root on it. Walk up from every element; meeting an element already
/// on this walk closes a ring, and the first link round it from there that
/// `cuttable` allows is cut (the link met, if none is).
fn cut_parent_loops(parent: &mut [Option<u32>], cuttable: impl Fn(usize) -> bool) {
    const UNSEEN: u8 = 0;
    const ON_WALK: u8 = 1;
    const DONE: u8 = 2;
    let n = parent.len();
    let mut seen = vec![UNSEEN; n];
    let mut walk = Vec::new();
    for start in 0..n {
        let mut cur = Some(start);
        while let Some(k) = cur {
            if seen[k] == ON_WALK {
                let up = |&c: &usize| parent[c].map(|p| p as usize - 1);
                let cut = std::iter::successors(Some(k), up)
                    .take(n)
                    .find(|&c| cuttable(c))
                    .unwrap_or(k);
                parent[cut] = None;
            }
            if seen[k] != UNSEEN {
                break;
            }
            seen[k] = ON_WALK;
            walk.push(k);
            cur = parent[k].map(|p| p as usize - 1);
        }
        for k in walk.drain(..) {
            seen[k] = DONE;
        }
    }
}

/// The most elements on a way from an element to the top of its tree. Many rules walk up from each element, and `:has`, which a page's
/// own CSS can bring to [`Dom::query_all`], recurses once for each level (impeccable#64). Chrome's HTML parser nests no deeper than
/// 512; a script can.
const MAX_DEPTH: usize = 1_000;

/// Cut each link to an element that would be deeper than [`MAX_DEPTH`]: it is the top of a tree of its own then, which no query from
/// the document reaches. `parent` has no loops.
fn cut_deep_chains(parent: &mut [Option<u32>]) {
    // The elements from the top to this one, 0 for not known yet.
    let mut depth = vec![0; parent.len()];
    let mut walk = Vec::new();
    for start in 0..parent.len() {
        let mut cur = Some(start);
        while let Some(k) = cur.filter(|&k| depth[k] == 0) {
            walk.push(k);
            cur = parent[k].map(|p| p as usize - 1);
        }
        while let Some(k) = walk.pop() {
            let above = parent[k].map_or(0, |p| depth[p as usize - 1]);
            if above == MAX_DEPTH {
                parent[k] = None;
                depth[k] = 1;
            } else {
                depth[k] = above + 1;
            }
        }
    }
}

fn rect4(v: &[f64; 4]) -> Rect {
    Rect::from_xywh(v[0], v[1], v[2], v[3])
}

/// [`Dom`] over a [`Snapshot`], with per-run memo tables, a fact table for
/// hit tests, and the record of what the run could not answer.
/// A hit test at one point: the top element and the element stack.
type PointHit = (Option<ElId>, Vec<ElId>);
/// The `closest` answers for one selector, by element.
type ClosestAnswers = HashMap<ElId, Option<ElId>>;

pub struct SnapshotDom {
    pub snap: Snapshot,
    hits: RefCell<HashMap<(u64, u64), PointHit>>,
    misses: RefCell<Vec<[f64; 2]>>,
    missed_keys: RefCell<HashSet<(u64, u64)>>,
    selectors: RefCell<HashMap<String, Option<Selector>>>,
    closest_cache: RefCell<HashMap<String, ClosestAnswers>>,
    text_cache: RefCell<HashMap<ElId, String>>,
    unknown_props: RefCell<Vec<String>>,
}

impl SnapshotDom {
    /// A [`Dom`] over `snap`. The id graph is loaded here, whoever built
    /// `snap`: one deserialized with serde and never passed through
    /// [`Snapshot::finish`] holds the JSON's ids as they came, and the walks
    /// (the selector engine's parent walk among them) trust a loaded graph.
    /// `finish` on a snapshot already finished changes nothing.
    pub fn new(mut snap: Snapshot) -> SnapshotDom {
        snap.finish();
        let dom = SnapshotDom {
            snap,
            hits: RefCell::new(HashMap::new()),
            misses: RefCell::new(Vec::new()),
            missed_keys: RefCell::new(HashSet::new()),
            selectors: RefCell::new(HashMap::new()),
            closest_cache: RefCell::new(HashMap::new()),
            text_cache: RefCell::new(HashMap::new()),
            unknown_props: RefCell::new(Vec::new()),
        };
        let inline: Vec<HitTest> = dom.snap.hits.clone();
        dom.add_hits(&inline);
        dom
    }

    pub fn from_json(json: &str) -> Result<SnapshotDom, serde_json::Error> {
        Ok(SnapshotDom::new(serde_json::from_str(json)?))
    }

    fn key(x: f64, y: f64) -> (u64, u64) {
        (x.to_bits(), y.to_bits())
    }

    fn add_hits(&self, hits: &[HitTest]) {
        let mut table = self.hits.borrow_mut();
        for h in hits {
            // Facts arrive as JSON too: an id that names no element is none. So is a top one that was cut off with what is below
            // MAX_DEPTH: the occlusion rule finds no way from it to its ancestors and would take it for a stranger that covers them.
            // In the stack it stays, as the contrast code reads the colors behind a text there.
            let in_document = |&id: &ElId| self.snap.ancestors_inclusive(id).last().is_some_and(|top| Some(top) == self.snap.document_element);
            let top = Some(h.top).filter(in_document);
            let stack = h.stack.iter().copied().filter(|&id| self.valid(id));
            table.insert(Self::key(h.x, h.y), (top, stack.collect()));
        }
    }

    /// Supply facts for an earlier [`Self::take_needs`].
    pub fn add_facts(&self, facts: &Facts) {
        self.add_hits(&facts.hits);
        // Answers may change what a later run asks; forget the misses.
        self.misses.borrow_mut().clear();
        self.missed_keys.borrow_mut().clear();
    }

    /// The questions the runs so far could not answer (drained).
    pub fn take_needs(&self) -> Needs {
        let hit_tests = std::mem::take(&mut *self.misses.borrow_mut());
        self.missed_keys.borrow_mut().clear();
        Needs { hit_tests }
    }

    /// Whether anything is pending.
    pub fn has_needs(&self) -> bool {
        !self.misses.borrow().is_empty()
    }

    /// Computed-style properties a rule asked for that the capture did not
    /// record (distinct, in first-read order).
    pub fn unknown_style_props(&self) -> Vec<String> {
        self.unknown_props.borrow().clone()
    }

    /// Forget per-run memo tables (selectors, closest, text) but keep facts.
    pub fn reset_memo(&self) {
        self.closest_cache.borrow_mut().clear();
    }

    fn hit(&self, x: f64, y: f64) -> Option<(Option<ElId>, Vec<ElId>)> {
        let k = Self::key(x, y);
        if let Some(v) = self.hits.borrow().get(&k) {
            return Some(v.clone());
        }
        if self.missed_keys.borrow_mut().insert(k) {
            self.misses.borrow_mut().push([x, y]);
        }
        None
    }

    fn with_selector<R>(
        &self,
        selector: &str,
        f: impl FnOnce(&Selector) -> R,
    ) -> Result<R, SelectorError> {
        let mut cache = self.selectors.borrow_mut();
        let entry = cache
            .entry(selector.to_string())
            .or_insert_with(|| Selector::parse(selector).ok());
        match entry {
            Some(sel) => Ok(f(sel)),
            None => Err(SelectorError),
        }
    }

    fn valid(&self, el: ElId) -> bool {
        el != 0 && (el as usize) <= self.snap.els.len()
    }
}

impl Dom for SnapshotDom {
    fn document_element(&self) -> Option<ElId> {
        self.snap.document_element
    }
    fn body(&self) -> Option<ElId> {
        self.snap.body
    }
    fn query_all(&self, root: Option<ElId>, selector: &str) -> Result<Vec<ElId>, SelectorError> {
        let mut out = Vec::new();
        self.snap.descendants(root, &mut out);
        let scope = root;
        self.with_selector(selector, |sel| {
            out.into_iter()
                .filter(|el| sel.matches(&self.snap, *el, scope))
                .collect()
        })
    }
    fn query_one(&self, root: Option<ElId>, selector: &str) -> Result<Option<ElId>, SelectorError> {
        let mut out = Vec::new();
        self.snap.descendants(root, &mut out);
        let scope = root;
        self.with_selector(selector, |sel| {
            out.into_iter()
                .find(|el| sel.matches(&self.snap, *el, scope))
        })
    }
    fn inner_width(&self) -> f64 {
        self.snap.inner_width
    }
    fn inner_height(&self) -> f64 {
        self.snap.inner_height
    }
    fn scroll_x(&self) -> f64 {
        self.snap.scroll_x
    }
    fn scroll_y(&self) -> f64 {
        self.snap.scroll_y
    }
    fn hostname(&self) -> String {
        self.snap.hostname.clone()
    }
    fn element_from_point(&self, x: f64, y: f64) -> Option<ElId> {
        self.hit(x, y).and_then(|(top, _)| top)
    }
    fn elements_from_point(&self, x: f64, y: f64) -> Vec<ElId> {
        self.hit(x, y).map(|(_, stack)| stack).unwrap_or_default()
    }
    fn css_escape(&self, s: &str) -> String {
        css_escape(s)
    }
    fn keyframes(&self, name: &str) -> Option<Vec<KeyframeFrame>> {
        if name.is_empty() {
            return None;
        }
        self.snap
            .keyframes
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, frames)| {
                frames
                    .iter()
                    .map(|decls| KeyframeFrame {
                        decls: decls.clone(),
                    })
                    .collect()
            })
    }
    fn document_html_for_patterns(&self) -> String {
        self.snap.html.clone()
    }
    fn linked_stylesheet_text(&self) -> String {
        self.snap.linked_css.clone()
    }
    fn tag_name(&self, el: ElId) -> String {
        self.snap.node(el).tag.clone()
    }
    fn namespace_uri(&self, el: ElId) -> String {
        self.snap.ns_uri(el).to_string()
    }
    fn parent(&self, el: ElId) -> Option<ElId> {
        self.snap.node(el).parent
    }
    fn children(&self, el: ElId) -> Vec<ElId> {
        self.snap.node(el).children.clone()
    }
    fn previous_element_sibling(&self, el: ElId) -> Option<ElId> {
        self.snap.previous_element_sibling(el)
    }
    fn next_element_sibling(&self, el: ElId) -> Option<ElId> {
        self.snap.next_element_sibling(el)
    }
    fn contains(&self, a: ElId, b: ElId) -> bool {
        self.valid(a) && self.snap.ancestors_inclusive(b).any(|c| c == a)
    }
    fn matches(&self, el: ElId, selector: &str) -> Result<bool, SelectorError> {
        self.with_selector(selector, |sel| {
            self.valid(el) && sel.matches(&self.snap, el, None)
        })
    }
    fn closest(&self, el: ElId, selector: &str) -> Result<Option<ElId>, SelectorError> {
        let mut cache = self.closest_cache.borrow_mut();
        if !cache.contains_key(selector) {
            cache.insert(selector.to_string(), HashMap::new());
        }
        let kept = cache.get_mut(selector).expect("just inserted");
        self.with_selector(selector, |sel| {
            // The answer goes to each element on the way: every element asks (impeccable#64).
            let mut below = Vec::new();
            let mut found = None;
            for c in self.snap.ancestors_inclusive(el) {
                if let Some(known) = kept.get(&c) {
                    found = *known;
                    break;
                }
                below.push(c);
                if sel.matches(&self.snap, c, None) {
                    found = Some(c);
                    break;
                }
            }
            kept.extend(below.into_iter().map(|c| (c, found)));
            found
        })
    }
    fn attr(&self, el: ElId, name: &str) -> Option<String> {
        // getAttribute lower-cases the name for HTML elements.
        let n = self.snap.node(el);
        if n.ns == 0 {
            let lower = name.to_ascii_lowercase();
            n.attrs
                .iter()
                .find(|(k, _)| *k == lower)
                .map(|(_, v)| v.clone())
        } else {
            n.attrs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.clone())
        }
    }
    fn id_prop(&self, el: ElId) -> Option<String> {
        if self.snap.node(el).id_shadowed {
            return None;
        }
        Some(self.attr(el, "id").unwrap_or_default())
    }
    fn class_name_prop(&self, el: ElId) -> Option<String> {
        if self.snap.node(el).class_not_string {
            return None;
        }
        Some(self.attr(el, "class").unwrap_or_default())
    }
    fn text_content(&self, el: ElId) -> String {
        if let Some(t) = self.text_cache.borrow().get(&el) {
            return t.clone();
        }
        let mut s = String::new();
        self.snap.text_content_into(el, &mut s);
        self.text_cache.borrow_mut().insert(el, s.clone());
        s
    }
    fn inner_text(&self, el: ElId) -> Option<String> {
        if Some(el) == self.snap.body {
            return self.snap.body_inner_text.clone().filter(|s| !s.is_empty());
        }
        None
    }
    fn direct_text_nodes(&self, el: ElId) -> Vec<String> {
        self.snap
            .node(el)
            .child_nodes
            .iter()
            .filter_map(|n| match n {
                ChildNode::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }
    fn is_content_editable(&self, el: ElId) -> bool {
        self.snap.node(el).content_editable
    }
    fn hidden_prop(&self, el: ElId) -> bool {
        self.snap.node(el).hidden
    }
    fn style(&self, el: ElId, prop: &str) -> String {
        match self.snap.style_value(el, prop) {
            Some(v) => v.to_string(),
            None => {
                let mut u = self.unknown_props.borrow_mut();
                if !u.iter().any(|p| p == prop) {
                    u.push(prop.to_string());
                }
                String::new()
            }
        }
    }
    fn pseudo_style(&self, el: ElId, pseudo: &str, prop: &str) -> Option<String> {
        let n = self.snap.node(el);
        if pseudo == "::placeholder" && prop == "color" {
            return n
                .placeholder_color
                .and_then(|idx| self.snap.strings.get(idx as usize).cloned());
        }
        let vals = match pseudo {
            "::before" | ":before" => n.before.as_ref(),
            "::after" | ":after" => n.after.as_ref(),
            _ => None,
        };
        match vals {
            None => {
                // Not recorded: the pseudo's `content` was none/empty (or the
                // pseudo is one no rule reads). Answer as a real browser
                // would for the gate every rule applies first.
                if prop == "content" {
                    Some("none".to_string())
                } else {
                    Some(String::new())
                }
            }
            Some(vals) => {
                let col = self.snap.pseudo_index.get(prop).copied();
                match col.and_then(|c| vals.get(c)) {
                    Some(idx) => Some(
                        self.snap
                            .strings
                            .get(*idx as usize)
                            .cloned()
                            .unwrap_or_default(),
                    ),
                    None => {
                        let mut u = self.unknown_props.borrow_mut();
                        let key = format!("{pseudo}{prop}");
                        if !u.contains(&key) {
                            u.push(key);
                        }
                        Some(String::new())
                    }
                }
            }
        }
    }
    fn rect(&self, el: ElId) -> Rect {
        self.snap
            .node(el)
            .rect
            .as_ref()
            .map(rect4)
            .unwrap_or_default()
    }
    fn client_width(&self, el: ElId) -> f64 {
        metric(&self.snap.node(el).metrics, 0)
    }
    fn client_height(&self, el: ElId) -> f64 {
        metric(&self.snap.node(el).metrics, 1)
    }
    fn client_left(&self, el: ElId) -> f64 {
        metric(&self.snap.node(el).metrics, 2)
    }
    fn scroll_width(&self, el: ElId) -> f64 {
        metric(&self.snap.node(el).metrics, 3)
    }
    fn scroll_left(&self, el: ElId) -> f64 {
        metric(&self.snap.node(el).metrics, 4)
    }
    fn offset_width(&self, el: ElId) -> f64 {
        metric(&self.snap.node(el).metrics, 5)
    }
    fn offset_height(&self, el: ElId) -> f64 {
        metric(&self.snap.node(el).metrics, 6)
    }
    fn check_visibility(&self, el: ElId) -> Option<bool> {
        match self.snap.node(el).visibility {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    fn direct_text_rect(&self, el: ElId) -> Option<Rect> {
        self.snap.node(el).direct_text_rect.as_ref().map(rect4)
    }
    /// Assembled from the per-element rects the capture recorded: the
    /// element's own, then each descendant's, in document order, merged into
    /// the lines they rendered as.
    ///
    /// `None` on a capture that never recorded them. The union in `d` is not
    /// an answer here: a paragraph with one long line and a short tail has
    /// the same union as one with two even lines, so dividing it by a line
    /// height would invent widths that nothing on the page rendered.
    fn text_line_rects(&self, el: ElId) -> Option<Vec<Rect>> {
        if !self.snap.text_lines {
            return None;
        }
        // The element's own rects, then each descendant's in document order.
        let mut ids = vec![el];
        self.snap.descendants(Some(el), &mut ids);
        let rects = ids
            .iter()
            .flat_map(|&id| self.snap.node(id).text_rects.iter().map(rect4))
            .collect();
        Some(super::dom::merge_text_rects_into_lines(rects))
    }
}

/// `undefined` read into a wasm f64 is NaN (`offsetWidth` on an SVG
/// element); a missing column reads the same way.
fn metric(m: &[Option<f64>], i: usize) -> f64 {
    match m.get(i) {
        Some(Some(v)) => *v,
        _ => f64::NAN,
    }
}

/// `CSS.escape(s)` (CSSOM serialize-an-identifier).
// One branch per CSSOM serialize-an-identifier step, even where two steps emit the same.
#[allow(clippy::if_same_then_else)]
pub fn css_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 4);
    let chars: Vec<char> = s.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        let code = c as u32;
        if code == 0 {
            out.push('\u{FFFD}');
        } else if (0x1..=0x1F).contains(&code) || code == 0x7F {
            out.push_str(&format!("\\{:x} ", code));
        } else if i == 0 && c.is_ascii_digit() {
            out.push_str(&format!("\\{:x} ", code));
        } else if i == 1 && c.is_ascii_digit() && chars[0] == '-' {
            out.push_str(&format!("\\{:x} ", code));
        } else if i == 0 && c == '-' && chars.len() == 1 {
            out.push('\\');
            out.push(c);
        } else if code >= 0x80 || c == '-' || c == '_' || c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            out.push('\\');
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(json: &str) -> SnapshotDom {
        SnapshotDom::from_json(json).expect("snapshot json")
    }

    const SMALL: &str = r#"{
      "v": 1, "hostname": "example.test", "innerWidth": 1280, "innerHeight": 800,
      "styleProps": ["display", "color"], "pseudoProps": ["content", "width"],
      "strings": ["block", "rgb(0, 0, 0)", "inline", "\"\"", "4px", "none"],
      "documentElement": 1, "body": 3,
      "els": [
        {"t":"HTML","c":[2,3],"a":[["lang","en"]],"s":[0,1],"r":[0,0,1280,800]},
        {"t":"HEAD","p":1,"c":[],"s":[5,1]},
        {"t":"BODY","p":1,"c":[4,"tail"],"a":[["class","home dark"]],"s":[0,1],"r":[0,0,1280,800]},
        {"t":"DIV","p":3,"c":["Hello ",5,6],"a":[["id","main"],["class","card feature"]],"s":[0,1],"r":[10,10,300,100],"b":[3,4]},
        {"t":"SPAN","p":4,"c":["world"],"s":[2,1],"r":[10,10,50,20],"st":["hover"]},
        {"t":"svg","n":1,"p":4,"c":[],"a":[["class","icon"]],"s":[2,1],"k":true}
      ]
    }"#;

    #[test]
    fn tree_and_text() {
        let d = snap(SMALL);
        assert_eq!(d.document_element(), Some(1));
        assert_eq!(d.body(), Some(3));
        assert_eq!(d.tag_name(4), "DIV");
        assert_eq!(d.parent(5), Some(4));
        assert_eq!(d.children(4), vec![5, 6]);
        assert_eq!(d.text_content(4), "Hello world");
        assert_eq!(d.text_content(3), "Hello worldtail");
        assert_eq!(d.direct_text_nodes(4), vec!["Hello ".to_string()]);
        assert_eq!(d.previous_element_sibling(6), Some(5));
        assert_eq!(d.next_element_sibling(5), Some(6));
        assert!(d.contains(3, 5));
        assert!(!d.contains(5, 3));
        assert_eq!(d.style(5, "display"), "inline");
        assert_eq!(d.style(5, "opacity"), "");
        assert_eq!(d.unknown_style_props(), vec!["opacity".to_string()]);
        assert_eq!(
            d.pseudo_style(4, "::before", "content").as_deref(),
            Some("\"\"")
        );
        assert_eq!(
            d.pseudo_style(4, "::before", "width").as_deref(),
            Some("4px")
        );
        assert_eq!(
            d.pseudo_style(5, "::before", "content").as_deref(),
            Some("none")
        );
        assert_eq!(d.class_name_prop(6), None);
        assert_eq!(d.class_name_prop(4).as_deref(), Some("card feature"));
        assert_eq!(d.id_prop(5).as_deref(), Some(""));
        assert_eq!(d.rect(4).right, 310.0);
        assert!(d.offset_width(6).is_nan());
    }

    #[test]
    fn placeholder_color_is_readable_as_pseudo_style() {
        let json = r#"{
          "v": 1, "hostname": "example.test", "innerWidth": 1280, "innerHeight": 800,
          "styleProps": ["display", "color"], "pseudoProps": ["content"],
          "strings": ["block", "rgb(0, 0, 0)", "rgb(187, 187, 187)"],
          "documentElement": 1, "body": 2,
          "els": [
            {"t":"HTML","c":[2],"s":[0,1],"r":[0,0,1280,800]},
            {"t":"BODY","p":1,"c":[3],"s":[0,1]},
            {"t":"INPUT","p":2,"c":[],"a":[["placeholder","Jane"]],"s":[0,1],"ph":2}
          ]
        }"#;
        let d = snap(json);
        assert_eq!(
            d.pseudo_style(3, "::placeholder", "color").as_deref(),
            Some("rgb(187, 187, 187)")
        );
        assert_eq!(d.pseudo_style(2, "::placeholder", "color"), None);
    }

    #[test]
    fn selectors_over_snapshot() {
        let d = snap(SMALL);
        assert_eq!(d.query_all(None, "*").unwrap(), vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(d.query_all(None, "body *").unwrap(), vec![4, 5, 6]);
        assert_eq!(d.query_all(Some(4), ":scope > span").unwrap(), vec![5]);
        assert_eq!(d.query_one(None, "#main").unwrap(), Some(4));
        assert_eq!(
            d.query_one(None, "div.card.feature > span:nth-of-type(1)")
                .unwrap(),
            Some(5)
        );
        assert_eq!(d.closest(5, "[class*=\"CARD\" i]").unwrap(), Some(4));
        assert_eq!(d.closest(5, ".nope").unwrap(), None);
        assert!(d.matches(5, "span:hover").unwrap());
        assert!(!d.matches(4, "div:hover").unwrap());
        assert!(d.matches(6, "svg").unwrap());
        assert!(
            !d.matches(6, "SVG").unwrap(),
            "svg type selectors are case-sensitive"
        );
        assert!(d.matches(4, "DIV").unwrap());
        assert!(d.matches(1, ":root").unwrap());
        assert!(d.matches(1, ":lang(en)").unwrap());
        assert!(d.matches(5, ":lang(en)").unwrap());
        assert!(d.matches(3, "body:has(> div)").unwrap());
        assert!(d.matches(2, ":empty").unwrap());
        assert!(!d.matches(4, ":empty").unwrap());
        assert!(!d.matches(4, "div::before").unwrap());
        assert!(d.matches(4, "div:foo").is_err());
        assert!(d.query_all(None, ".x)").is_err());
        assert_eq!(
            d.query_all(None, "h1, h2, [role=\"heading\"]").unwrap(),
            Vec::<u32>::new()
        );
    }

    #[test]
    fn hit_tests_are_demand_driven() {
        let d = snap(SMALL);
        assert_eq!(d.element_from_point(20.0, 20.0), None);
        assert!(d.has_needs());
        let needs = d.take_needs();
        assert_eq!(needs.hit_tests, vec![[20.0, 20.0]]);
        d.add_facts(&Facts {
            hits: vec![HitTest {
                x: 20.0,
                y: 20.0,
                top: 5,
                stack: vec![5, 4, 3, 1],
            }],
        });
        assert_eq!(d.element_from_point(20.0, 20.0), Some(5));
        assert_eq!(d.elements_from_point(20.0, 20.0), vec![5, 4, 3, 1]);
        assert!(!d.has_needs());
    }

    /// A capture that recorded the text rects hands over the lines; one that
    /// did not says so, and the caller stands down rather than reading lines
    /// out of a union.
    #[test]
    fn text_lines_come_from_the_capture_or_not_at_all() {
        const OLD: &str = r#"{
          "v": 1, "documentElement": 1, "body": 2,
          "els": [
            {"t":"HTML","c":[2]},
            {"t":"BODY","p":1,"c":[3]},
            {"t":"P","p":2,"c":["hello"],"d":[0,100,1000,43]}
          ]
        }"#;
        assert_eq!(snap(OLD).text_line_rects(3), None);

        // Each element records only its own text rects; an element's lines
        // are assembled from its own plus its descendants'. Here the `<p>`
        // wraps once and an inline `<b>` sits in the middle of its first
        // line, so the first line arrives in three pieces from two elements.
        const NEW: &str = r#"{
          "v": 1, "textLines": true, "documentElement": 1, "body": 2,
          "els": [
            {"t":"HTML","c":[2]},
            {"t":"BODY","p":1,"c":[3]},
            {"t":"P","p":2,"c":["hello ",4," there"],"d":[0,100,1000,43],
             "dl":[[0,100,600,19],[700,100,300,19],[0,124,120,19]]},
            {"t":"B","p":3,"c":["bold"],"d":[600,100,100,19],"dl":[[600,100,100,19]]}
          ]
        }"#;
        let lines = snap(NEW).text_line_rects(3).expect("lines");
        assert_eq!(lines.len(), 2);
        assert_eq!((lines[0].left, lines[0].width), (0.0, 1000.0));
        assert_eq!((lines[1].top, lines[1].width), (124.0, 120.0));
        // The `<b>` on its own is the one line it rendered.
        assert_eq!(snap(NEW).text_line_rects(4).expect("lines").len(), 1);
        // An element the capture found no rendered text under is not
        // "unknown" — it is an element with no lines.
        assert_eq!(snap(NEW).text_line_rects(1).map(|l| l.len()), Some(2));
    }

    #[test]
    fn css_escape_matches_spec() {
        assert_eq!(css_escape("foo"), "foo");
        assert_eq!(css_escape("1st"), "\\31 st");
        assert_eq!(css_escape("-1"), "-\\31 ");
        assert_eq!(css_escape("-"), "\\-");
        assert_eq!(css_escape("a b.c"), "a\\ b\\.c");
        assert_eq!(css_escape("\u{0}x"), "\u{FFFD}x");
        assert_eq!(css_escape("é"), "é");
        assert_eq!(css_escape("a\u{1}"), "a\\1 ");
    }

    /// Set for the child process. Without it such a test does nothing: with `--include-ignored` it would run in the test binary, and
    /// an overflow would end the whole run (impeccable#64).
    const IN_CHILD: &str = "IMPECCABLE_TEST_IN_CHILD";
    /// What such a test prints once it has walked. A pass alone does not say that it did.
    const WALKED: &str = "walked in the child process";

    /// Runs the `#[ignore]`d test `name` of this module in a child process
    /// of this test binary, and fails unless it passed there. A stack
    /// overflow aborts the process it happens in: in the child it fails this
    /// one test instead of ending the whole test run.
    fn run_in_child(name: &str) {
        let module = module_path!().split_once("::").map_or("", |(_, m)| m);
        let test = format!("{module}::{name}");
        let exe = std::env::current_exe().expect("the test binary");
        let out = std::process::Command::new(exe)
            .args([test.as_str(), "--exact", "--ignored", "--test-threads=1", "--nocapture"])
            .env(IN_CHILD, "1")
            .output()
            .expect("run the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        // "1 passed", not just a zero exit: a name that matched no test
        // would exit 0 having run nothing.
        assert!(
            out.status.success() && stdout.contains("test result: ok. 1 passed;") && stdout.contains(WALKED),
            "{test} in a child process: {}\n{stdout}{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Runs `f` on a thread with a small stack.
    fn on_small_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(128 * 1024)
            .spawn(f)
            .expect("spawn")
            .join()
            .expect("walk finished");
    }

    /// Ticket #32: an id in the JSON that names no element is dropped at load.
    #[test]
    fn out_of_range_ids_are_dropped_at_load() {
        // The ticket's document: one element whose child id 2 does not exist.
        let d = snap(r#"{"documentElement":1,"els":[{"t":"HTML","c":[2]}]}"#);
        assert_eq!(d.children(1), Vec::<ElId>::new());
        assert_eq!(d.query_all(None, "*").unwrap(), vec![1]);
        assert_eq!(d.text_content(1), "");
        assert_eq!(d.closest(1, "html").unwrap(), Some(1));
        assert!(d.contains(1, 1));

        // A child id of 0 and ids past the end, among good children and text.
        let d = snap(
            r#"{"documentElement":1,"body":2,"els":[
              {"t":"HTML","c":[0,"a",2,3,"b"]},{"t":"BODY","c":["x",4294967295]}]}"#,
        );
        assert_eq!(d.children(1), vec![2]);
        assert_eq!(d.children(2), Vec::<ElId>::new());
        assert_eq!(d.parent(2), Some(1));
        assert_eq!(d.query_all(None, "*").unwrap(), vec![1, 2]);
        assert_eq!(d.text_content(1), "axb");
        assert_eq!(d.closest(2, "html").unwrap(), Some(1));
        assert!(d.contains(1, 2));

        // `documentElement` and `body` out of range.
        for json in [
            r#"{"documentElement":2,"body":3,"els":[{"t":"HTML"}]}"#,
            r#"{"documentElement":0,"body":0,"els":[{"t":"HTML"}]}"#,
        ] {
            let d = snap(json);
            assert_eq!(d.document_element(), None);
            assert_eq!(d.body(), None);
            assert_eq!(d.query_all(None, "*").unwrap(), Vec::<ElId>::new());
            assert_eq!(d.query_one(None, "body").unwrap(), None);
        }
    }

    /// Ticket #33: the loaded graph is a forest, whatever the JSON says. Each
    /// case asserts on the graph before it walks it, so on a cyclic graph the
    /// test fails there instead of hanging in a walk.
    #[test]
    fn cyclic_ids_load_as_a_forest() {
        // The ticket's document: HTML and BODY each list the other.
        let d = snap(
            r#"{"documentElement":1,"body":2,
              "els":[{"t":"HTML","c":[2]},{"t":"BODY","c":[1]}]}"#,
        );
        assert_eq!(d.parent(1), None);
        assert_eq!(d.parent(2), Some(1));
        assert_eq!(d.children(2), Vec::<ElId>::new());
        assert_eq!(d.query_all(None, "*").unwrap(), vec![1, 2]);
        assert_eq!(d.text_content(1), "");
        assert_eq!(d.closest(2, "html").unwrap(), Some(1));
        assert_eq!(d.closest(1, "body").unwrap(), None);
        assert!(d.contains(1, 2));
        assert!(!d.contains(2, 1));

        // An element that is its own child.
        let d = snap(
            r#"{"documentElement":1,
              "els":[{"t":"HTML","c":[1,2,"t"]},{"t":"BODY","c":[2,"u"]}]}"#,
        );
        assert_eq!(d.parent(1), None);
        assert_eq!(d.parent(2), Some(1));
        assert_eq!(d.children(1), vec![2]);
        assert_eq!(d.children(2), Vec::<ElId>::new());
        assert_eq!(d.query_all(None, "*").unwrap(), vec![1, 2]);
        assert_eq!(d.text_content(1), "ut");

        // Elements listed by two parents, and twice by one: the first
        // listing wins and the others are dropped.
        let d = snap(
            r#"{"documentElement":1,"els":[
              {"t":"HTML","c":[2,3,3]},{"t":"HEAD","c":[3,4]},
              {"t":"BODY","c":[2,4,"x"]},{"t":"P","c":["y"]}]}"#,
        );
        assert_eq!(d.parent(2), Some(1));
        assert_eq!(d.parent(3), Some(1));
        assert_eq!(d.parent(4), Some(2));
        assert_eq!(d.children(1), vec![2, 3]);
        assert_eq!(d.children(2), vec![4]);
        assert_eq!(d.children(3), Vec::<ElId>::new());
        assert_eq!(d.next_element_sibling(2), Some(3));
        assert_eq!(d.previous_element_sibling(3), Some(2));
        assert_eq!(d.next_element_sibling(3), None);
        assert_eq!(d.query_all(None, "*").unwrap(), vec![1, 2, 4, 3]);
        assert_eq!(d.text_content(1), "yx");
        assert_eq!(d.closest(4, "html").unwrap(), Some(1));
        assert!(d.contains(2, 4));
        assert!(!d.contains(3, 4));

        // A loop that does not reach `documentElement` is cut, so it ends.
        let d = snap(
            r#"{"documentElement":1,
              "els":[{"t":"HTML"},{"t":"A","c":[3]},{"t":"B","c":[2]}]}"#,
        );
        assert_eq!(d.parent(2), None);
        assert_eq!(d.parent(3), Some(2));
        assert_eq!(d.children(3), Vec::<ElId>::new());
        assert_eq!(d.query_all(Some(2), "*").unwrap(), vec![3]);
        assert_eq!(d.query_all(None, "*").unwrap(), vec![1]);
        assert_eq!(d.closest(3, "html").unwrap(), None);
        assert!(!d.contains(3, 2));
    }

    /// An element id a caller passes that the snapshot does not hold reads
    /// as an element with nothing on it.
    #[test]
    fn unknown_element_ids_answer_neutrally() {
        let d = snap(SMALL);
        for el in [0, 7, ElId::MAX] {
            assert_eq!(d.tag_name(el), "");
            assert_eq!(d.parent(el), None);
            assert_eq!(d.children(el), Vec::<ElId>::new());
            assert_eq!(d.previous_element_sibling(el), None);
            assert_eq!(d.next_element_sibling(el), None);
            assert!(!d.contains(1, el));
            assert!(!d.contains(el, 1));
            assert!(!d.matches(el, "*").unwrap());
            assert_eq!(d.closest(el, "*").unwrap(), None);
            assert_eq!(d.query_all(Some(el), "*").unwrap(), Vec::<ElId>::new());
            assert_eq!(d.text_content(el), "");
            assert_eq!(d.direct_text_nodes(el), Vec::<String>::new());
            assert_eq!(d.attr(el, "class"), None);
            assert_eq!(d.style(el, "display"), "");
            assert_eq!(
                d.pseudo_style(el, "::before", "content").as_deref(),
                Some("none")
            );
            assert_eq!(d.rect(el), Rect::default());
            assert_eq!(d.check_visibility(el), None);
        }
    }

    #[test]
    fn hit_ids_outside_the_snapshot_are_dropped() {
        let d = snap(
            r#"{"documentElement":1,"els":[{"t":"HTML"}],
              "hits":[{"x":1,"y":2,"top":5,"stack":[5,1,0]}]}"#,
        );
        assert_eq!(d.element_from_point(1.0, 2.0), None);
        assert_eq!(d.elements_from_point(1.0, 2.0), vec![1]);
        d.add_facts(&Facts {
            hits: vec![HitTest {
                x: 3.0,
                y: 4.0,
                top: 9,
                stack: vec![9, 1],
            }],
        });
        assert_eq!(d.element_from_point(3.0, 4.0), None);
        assert_eq!(d.elements_from_point(3.0, 4.0), vec![1]);
    }

    /// A snapshot `finish` has to repair: an element listing itself, one
    /// listing `documentElement`, ids past the end, a loop of child listings,
    /// and `p` fields on listed and unlisted elements, kept and dropped.
    const MALFORMED: &str = r#"{"documentElement":1,"body":3,"els":[
      {"t":"HTML","p":3,"c":[2,3]},{"t":"HEAD","c":[2,99]},
      {"t":"BODY","p":1,"c":[4,"t",1,99]},{"t":"DIV","c":[5]},{"t":"P","p":4,"c":["x"]},
      {"t":"A","p":3,"c":[7]},{"t":"B","c":[6]},
      {"t":"SPAN","p":4},{"t":"I","p":9},{"t":"EM","p":99},{"t":"U","p":12},{"t":"S","p":11},
      {"t":"DIV","p":14,"c":[14]},{"t":"SPAN"}]}"#;

    /// `SnapshotDom::new` loads the id graph itself. A `Snapshot` read with
    /// serde and never finished, whose `p` links loop, spun for ever in the
    /// selector engine's parent walk; the graph is asserted on first, so a
    /// regression fails there instead of hanging.
    #[test]
    fn new_loads_a_snapshot_that_was_never_finished() {
        let raw: Snapshot = serde_json::from_str(
            r#"{"documentElement":1,"els":[{"t":"HTML","p":2},{"t":"BODY","p":1}]}"#,
        )
        .expect("snapshot json");
        let d = SnapshotDom::new(raw);
        assert_eq!(d.parent(1), None);
        assert_eq!(d.parent(2), Some(1));
        assert_eq!(d.children(1), Vec::<ElId>::new());
        assert!(!d.matches(2, "div *").unwrap());
        assert!(d.matches(2, "html *").unwrap());
        assert_eq!(d.closest(2, "div").unwrap(), None);
        assert!(!d.contains(2, 1));
    }

    /// `finish` a second time changes nothing, on a well-formed snapshot and
    /// on one it had to repair: `SnapshotDom::new` runs it again on every
    /// snapshot `Snapshot::from_json` or a caller already finished.
    #[test]
    fn finish_twice_is_finish_once() {
        for json in [SMALL, MALFORMED] {
            let once = Snapshot::from_json(json).expect("snapshot json");
            let mut twice = once.clone();
            twice.finish();
            assert_eq!(
                serde_json::to_string(&twice).unwrap(),
                serde_json::to_string(&once).unwrap()
            );
            assert_eq!(format!("{:?}", twice.els), format!("{:?}", once.els));
            assert_eq!(twice.style_index, once.style_index);
            assert_eq!(twice.pseudo_index, once.pseudo_index);
        }
    }

    /// The wire's `p`: an element that no child list names keeps a `p` that
    /// names another element and closes no loop, as the loader before this
    /// one did; any other `p` is dropped. Each case is asserted on the graph.
    #[test]
    fn p_is_kept_only_on_an_element_no_child_list_names() {
        let d = snap(MALFORMED);
        // Kept: SPAN (8) is listed by no one and its `p` names DIV (4), which
        // does not list it either.
        assert_eq!(d.parent(8), Some(4));
        assert_eq!(d.children(4), vec![5]);
        assert!(d.contains(3, 8));
        assert_eq!(d.closest(8, "body").unwrap(), Some(3));
        // Dropped: on `documentElement`, naming the element itself, naming
        // no element.
        assert_eq!(d.parent(1), None);
        assert_eq!(d.parent(9), None);
        assert_eq!(d.parent(10), None);
        // Dropped: on an element a child list names, here in a listing loop
        // that is cut at A (6), whose `p` names BODY.
        assert_eq!(d.parent(6), None);
        assert_eq!(d.parent(7), Some(6));
        // Two `p` that name each other: one of them goes.
        assert_eq!(d.parent(11), None);
        assert_eq!(d.parent(12), Some(11));
        // A `p` naming the element's own child closes a loop with that
        // listing: the `p` goes and the listing stays.
        assert_eq!(d.parent(13), None);
        assert_eq!(d.parent(14), Some(13));
        assert_eq!(d.children(13), vec![14]);
        // Every parent chain ends.
        for el in 1..=d.snap.len() as ElId {
            let mut chain = std::iter::successors(Some(el), |&c| d.parent(c));
            assert_eq!(chain.nth(d.snap.len()), None, "{el}'s parents loop");
        }
    }

    /// Which link goes where two are wrong together (impeccable#64). `(json, the parent of each element)`.
    #[test]
    fn each_rule_for_a_wrong_link_picks_the_right_one() {
        for (json, parents) in [
            // An element that lists itself first, and is listed by another one: it is the child of that one.
            (r#"{"documentElement":1,"els":[{"t":"HTML","c":[2]},{"t":"BODY","c":[4]},{"t":"P","c":[3,"x"]},{"t":"DIV","c":[3]}]}"#, vec![None, Some(1), Some(4), Some(2)]),
            // `documentElement` has no parent: neither its own `p` nor a listing gives it one, also where that closes no loop.
            (r#"{"documentElement":1,"els":[{"t":"HTML","p":2},{"t":"X"}]}"#, vec![None, None]),
            (r#"{"documentElement":1,"els":[{"t":"HTML"},{"t":"X","c":[1]}]}"#, vec![None, None]),
            // A `p` that closes a loop with a listing: the `p` goes, also where the walk meets the listing first.
            (r#"{"documentElement":1,"els":[{"t":"HTML"},{"t":"Y"},{"t":"X","c":[2],"p":2}]}"#, vec![None, Some(3), None]),
        ] {
            let d = snap(json);
            let found: Vec<Option<ElId>> = (1..=d.snap.len() as ElId).map(|el| d.parent(el)).collect();
            assert_eq!(found, parents, "{json}");
        }
    }

    /// The occlusion rule asks whether what it hit is in the text it lies on, which a cut element cannot say. The stack keeps it.
    #[test]
    fn a_top_hit_below_the_cut_is_none() {
        let max = MAX_DEPTH as ElId;
        let json = chain(max + 10);
        let hits = format!(r#""hits":[{{"x":1,"y":1,"top":{0},"stack":[{0},{max},1,99999]}},{{"x":2,"y":2,"top":{max},"stack":[{max}]}}],"els""#, max + 1);
        let d = snap(&json.replacen(r#""els""#, &hits, 1));
        assert_eq!(d.element_from_point(1.0, 1.0), None);
        assert_eq!(d.elements_from_point(1.0, 1.0), [max + 1, max, 1]);
        assert_eq!(d.element_from_point(2.0, 2.0), Some(max));
        assert!(!d.has_needs(), "it is answered, not asked again");
    }

    /// `closest` answers from what is known of an element above (impeccable#64): the answers are those of a walk to the top, in whatever
    /// order the elements ask.
    #[test]
    fn closest_is_the_answer_of_a_walk_in_any_order() {
        const NESTED: &str = r#"{"documentElement":1,"body":3,"els":[
            {"t":"HTML","c":[2,3]},{"t":"HEAD","c":[]},{"t":"BODY","c":[4,8]},
            {"t":"DIV","a":[["class","x"]],"c":[5]},{"t":"SECTION","c":[6,7]},{"t":"DIV","a":[["class","x"]],"c":[]},{"t":"P","c":["t"]},
            {"t":"SVG","n":1,"c":[9]},{"t":"BODY","c":[10]},{"t":"P","c":["t"]}]}"#;
        for json in [SMALL, MALFORMED, NESTED] {
            let ids: Vec<ElId> = (1..=snap(json).snap.len() as ElId).collect();
            for order in [ids.clone(), ids.iter().rev().copied().collect()] {
                let d = snap(json);
                for selector in ["div", ".x", ".x, body", "html > *", "section .x", ":root", ".none"] {
                    for &el in &order {
                        let walk = std::iter::successors(Some(el), |&c| d.parent(c)).find(|&c| d.matches(c, selector).unwrap());
                        assert_eq!(d.closest(el, selector).unwrap(), walk, "{selector} of {el} in {json}");
                    }
                }
                assert!(d.closest(1, "p:nonsense").is_err());
            }
        }
    }

    #[test]
    fn closest_keeps_its_answer_for_each_element_on_the_way() {
        let d = snap(&chain(500));
        assert_eq!(d.closest(500, "html").unwrap(), Some(1));
        assert_eq!(d.closest_cache.borrow()["html"].len(), 500);
    }

    /// `depth` elements, each in the one before: HTML, DIVs and a P with the text `end`.
    fn chain(depth: u32) -> String {
        let mut els = vec![r#"{"t":"HTML","c":[2]}"#.to_string()];
        els.extend((2..depth).map(|id| format!(r#"{{"t":"DIV","c":[{}]}}"#, id + 1)));
        els.push(r#"{"t":"P","c":["end"],"dl":[[0,0,10,10]]}"#.to_string());
        format!(r#"{{"documentElement":1,"textLines":true,"els":[{}]}}"#, els.join(","))
    }

    #[test]
    fn a_tree_deeper_than_the_limit_is_cut() {
        let max = MAX_DEPTH as ElId;
        let way_up = |d: &SnapshotDom, el| std::iter::successors(Some(el), |&c| d.parent(c)).count();
        let whole = snap(&chain(max));
        assert_eq!(way_up(&whole, max), MAX_DEPTH);
        assert_eq!(whole.text_content(1), "end");
        // This one recurses in the `selectors` library, once for each level.
        assert_eq!(whole.query_all(None, "div:has(p)").unwrap().len(), MAX_DEPTH - 2);
        // Two cuts, and the elements of the last piece are met before what is above them: `els` is turned round.
        let deep = 2 * max + 10;
        for json in [chain(deep), {
            let els: Vec<String> = (1..=deep).map(|id| if id == 1 { r#"{"t":"P"}"#.to_string() } else { format!(r#"{{"t":"DIV","c":[{}]}}"#, id - 1) }).collect();
            format!(r#"{{"documentElement":{deep},"els":[{}]}}"#, els.join(","))
        }] {
            let d = snap(&json);
            assert_eq!((1..=deep).map(|el| way_up(&d, el)).max(), Some(MAX_DEPTH));
            assert_eq!((1..=deep).filter(|&el| d.parent(el).is_none()).count(), 3);
            assert_eq!(d.query_all(None, "*").unwrap().len(), MAX_DEPTH);
            assert!(d.query_all(None, "p").unwrap().is_empty(), "below the cut");
            let mut twice = d.snap.clone();
            twice.finish();
            assert_eq!(format!("{:?}", twice.els), format!("{:?}", d.snap.els));
        }
    }

    /// The deepest tree there is after the cut is walked on a small stack.
    /// The walk runs in a child process, so one that needs too much of it
    /// overflows the child's stack and fails this test, not the test binary.
    #[test]
    fn the_deepest_tree_is_walked_on_a_small_stack() {
        run_in_child("the_deepest_tree_is_walked_on_a_small_stack_in_child");
    }

    #[test]
    #[ignore = "run by the_deepest_tree_is_walked_on_a_small_stack, in a child process"]
    fn the_deepest_tree_is_walked_on_a_small_stack_in_child() {
        if std::env::var_os(IN_CHILD).is_none() {
            return;
        }
        const DEPTH: u32 = MAX_DEPTH as u32;
        on_small_stack(|| {
            let d = snap(&chain(DEPTH));
            assert_eq!(d.query_all(None, "*").unwrap().len(), DEPTH as usize);
            assert_eq!(d.query_one(None, "p").unwrap(), Some(DEPTH));
            assert_eq!(d.text_content(1), "end");
            assert_eq!(d.text_line_rects(1).map(|l| l.len()), Some(1));
            assert_eq!(d.closest(DEPTH, ":root").unwrap(), Some(1));
            assert!(d.contains(1, DEPTH));
        });
        println!("{WALKED}");
    }
}
