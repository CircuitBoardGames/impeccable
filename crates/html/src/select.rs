//! Selector engine for the static DOM: the `selectors` crate parser and
//! matcher over the html5ever tree, configured to observe css-select's
//! pseudo-class surface (what the JS engine sees through `css-select`):
//!
//! - tree-structural pseudos (`:root`, `:empty`, `:first-child`, `:nth-*`,
//!   `:not`, `:is`/`:where`/`:matches`, `:has`, `:scope`) parse natively;
//! - `:hover` / `:active` / `:visited` parse and never match (css-select's
//!   `dynamicStatePseudo` with no adapter hook is `falseFunc`);
//! - css-select's alias pseudos (`:link`, `:any-link`, `:disabled`,
//!   `:enabled`, `:checked`, `:required`, `:optional`, `:read-only`,
//!   `:read-write`, `:selected`, `:checkbox`, `:file`, `:password`,
//!   `:radio`, `:reset`, `:image`, `:submit`, `:parent`, `:header`,
//!   `:button`, `:input`, `:text`) match through the alias selector text;
//! - `:contains()` / `:icontains()` / `:lang()` are supported;
//! - anything else (`:focus`, `:target`, `::before`, `::placeholder`, ...)
//!   is a parse error, exactly where css-select throws, so the callers skip
//!   the rule the same way `try { selectAll } catch {}` does in JS.
//!
//! Two differences: a selector that is nested too deep or has too many steps is an error here (impeccable#156), and a query of the
//! page that asks the tree too often has no answer (impeccable#159).
//!
//! Selector parse errors are recorded by the callers (see
//! `StaticDocument::unsupported_selectors`) for the parity report.

use crate::cascade::csstree::tokenizer::{nesting, MAX_NESTING};
use cssparser::{match_ignore_ascii_case, CowRcStr, Parser as CssParser, SourceLocation, ToCss};
use ego_tree::NodeRef;
use html5ever::Namespace;
use scraper::selector::{CssLocalName, CssString};
use scraper::Node;
use selectors::attr::{AttrSelectorOperation, AttrSelectorOperator, CaseSensitivity, NamespaceConstraint};
use selectors::bloom::BloomFilter;
use selectors::context::MatchingContext;
use selectors::parser::{
    self, Component, NonTSPseudoClass as NonTSPseudoClassTrait, ParseRelative,
    PseudoElement as PseudoElementTrait, SelectorList, SelectorParseErrorKind,
};
use selectors::{matching, Element, OpaqueElement};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;

/// The `SelectorImpl` of the static engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Impl;

impl parser::SelectorImpl for Impl {
    type AttrValue = CssString;
    type Identifier = CssLocalName;
    type LocalName = CssLocalName;
    type NamespacePrefix = CssLocalName;
    type NamespaceUrl = Namespace;
    type BorrowedNamespaceUrl = Namespace;
    type BorrowedLocalName = CssLocalName;
    type NonTSPseudoClass = PseudoClass;
    type PseudoElement = PseudoElement;
    type ExtraMatchingData<'a> = ();
}

/// css-select's `textControl` alias fragment.
const TEXT_CONTROL: &str = "input:is([type=text i],[type=search i],[type=url i],[type=tel i],[type=email i],[type=password i],[type=date i],[type=month i],[type=week i],[type=time i],[type=datetime-local i],[type=number i])";

/// css-select `aliases` (pseudo-selectors/aliases.js), name -> selector.
/// `:text`'s `[type!='']` (a css-what extension) is spelled as the
/// equivalent `[type=""]`.
fn alias_selector(name: &str) -> Option<String> {
    let s = match name {
        "any-link" => ":is(a, area, link)[href]".to_string(),
        "link" => ":any-link:not(:visited)".to_string(),
        "disabled" => ":is(:is(button, input, select, textarea, optgroup, option)[disabled], optgroup[disabled] > option, fieldset[disabled]:not(fieldset[disabled] legend:first-of-type *))".to_string(),
        "enabled" => ":is(button, input, select, textarea, optgroup, option, fieldset):not(:disabled)".to_string(),
        "checked" => ":is(:is(input[type=radio], input[type=checkbox])[checked], :selected)".to_string(),
        "required" => ":is(input, select, textarea)[required]".to_string(),
        "optional" => ":is(input, select, textarea):not([required])".to_string(),
        "read-only" => format!("[readonly]:is(textarea, {TEXT_CONTROL})"),
        "read-write" => format!(":not([readonly]):is(textarea, {TEXT_CONTROL})"),
        "selected" => "option:is([selected], select:not([multiple]):not(:has(> option[selected])) > :first-of-type)".to_string(),
        "checkbox" => "[type=checkbox]".to_string(),
        "file" => "[type=file]".to_string(),
        "password" => "[type=password]".to_string(),
        "radio" => "[type=radio]".to_string(),
        "reset" => "[type=reset]".to_string(),
        "image" => "[type=image]".to_string(),
        "submit" => "[type=submit]".to_string(),
        "parent" => ":not(:empty)".to_string(),
        "header" => ":is(h1, h2, h3, h4, h5, h6)".to_string(),
        "button" => ":is(button, input[type=button])".to_string(),
        "input" => ":is(input, textarea, select, button)".to_string(),
        "text" => "input:is([type=\"\"], [type=text])".to_string(),
        _ => return None,
    };
    Some(s)
}

/// Non-tree-structural pseudo-classes css-select understands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PseudoClass {
    /// `:hover` / `:active` / `:visited`: parse, never match.
    Dynamic(&'static str),
    /// A css-select alias, matched through its selector text.
    Alias(&'static str),
    Contains(String),
    IContains(String),
    Lang(String),
}

impl NonTSPseudoClassTrait for PseudoClass {
    type Impl = Impl;
    fn is_active_or_hover(&self) -> bool {
        matches!(
            self,
            PseudoClass::Dynamic("hover") | PseudoClass::Dynamic("active")
        )
    }
    fn is_user_action_state(&self) -> bool {
        matches!(self, PseudoClass::Dynamic(_))
    }
}

impl ToCss for PseudoClass {
    fn to_css<W: fmt::Write>(&self, dest: &mut W) -> fmt::Result {
        match self {
            PseudoClass::Dynamic(n) | PseudoClass::Alias(n) => write!(dest, ":{}", n),
            PseudoClass::Contains(s) => write!(dest, ":contains({})", s),
            PseudoClass::IContains(s) => write!(dest, ":icontains({})", s),
            PseudoClass::Lang(s) => write!(dest, ":lang({})", s),
        }
    }
}

/// Pseudo-elements are never parsed (css-select throws on them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PseudoElement {}

impl PseudoElementTrait for PseudoElement {
    type Impl = Impl;
}

impl ToCss for PseudoElement {
    fn to_css<W: fmt::Write>(&self, dest: &mut W) -> fmt::Result {
        dest.write_str("")
    }
}

const ALIAS_NAMES: &[&str] = &[
    "any-link",
    "link",
    "disabled",
    "enabled",
    "checked",
    "required",
    "optional",
    "read-only",
    "read-write",
    "selected",
    "checkbox",
    "file",
    "password",
    "radio",
    "reset",
    "image",
    "submit",
    "parent",
    "header",
    "button",
    "input",
    "text",
];

struct SelParser;

impl<'i> parser::Parser<'i> for SelParser {
    type Impl = Impl;
    type Error = SelectorParseErrorKind<'i>;

    fn parse_is_and_where(&self) -> bool {
        true
    }
    fn parse_has(&self) -> bool {
        true
    }
    fn is_is_alias(&self, name: &str) -> bool {
        name.eq_ignore_ascii_case("matches")
    }
    /// css-select throws on any invalid selector inside `:is()` / `:has()`.
    fn allow_forgiving_selectors(&self) -> bool {
        false
    }

    fn parse_non_ts_pseudo_class(
        &self,
        location: SourceLocation,
        name: CowRcStr<'i>,
    ) -> Result<PseudoClass, cssparser::ParseError<'i, Self::Error>> {
        let lower = name.to_ascii_lowercase();
        match lower.as_str() {
            "hover" => return Ok(PseudoClass::Dynamic("hover")),
            "active" => return Ok(PseudoClass::Dynamic("active")),
            "visited" => return Ok(PseudoClass::Dynamic("visited")),
            _ => {}
        }
        if let Some(n) = ALIAS_NAMES.iter().find(|n| **n == lower) {
            return Ok(PseudoClass::Alias(n));
        }
        Err(
            location.new_custom_error(SelectorParseErrorKind::UnsupportedPseudoClassOrElement(
                name,
            )),
        )
    }

    fn parse_non_ts_functional_pseudo_class<'t>(
        &self,
        name: CowRcStr<'i>,
        parser: &mut CssParser<'i, 't>,
        _after_part: bool,
    ) -> Result<PseudoClass, cssparser::ParseError<'i, Self::Error>> {
        match_ignore_ascii_case! { &name,
            "contains" | "icontains" => {
                let start = parser.position();
                while parser.next_including_whitespace().is_ok() {}
                let raw = parser.slice_from(start).trim();
                // css-what strips one layer of matching quotes.
                let text = if raw.len() >= 2
                    && ((raw.starts_with('"') && raw.ends_with('"'))
                        || (raw.starts_with('\'') && raw.ends_with('\'')))
                {
                    raw[1..raw.len() - 1].to_string()
                } else {
                    raw.to_string()
                };
                if name.eq_ignore_ascii_case("contains") {
                    return Ok(PseudoClass::Contains(text));
                }
                return Ok(PseudoClass::IContains(text.to_lowercase()));
            },
            "lang" => {
                let lang = parser.expect_ident_or_string()?.as_ref().to_owned();
                return Ok(PseudoClass::Lang(lang));
            },
            _ => {}
        }
        Err(
            parser.new_custom_error(SelectorParseErrorKind::UnsupportedPseudoClassOrElement(
                name,
            )),
        )
    }
}

/// Whether `text` could have cssparser, which reads the selectors, inside of too many brackets. `nesting` reads it as css-tree does, and the
/// two do not end each `url(` at the same place. They differ only where one of these is in the text: then each `(` counts, open or not.
fn too_deep(text: &str) -> bool {
    let read_alike = !text.contains(['\\', '\0', '"', '\'']) && !text.contains("/*") && !text.to_ascii_lowercase().contains("url(");
    let depth = if read_alike { nesting(text) } else { text.matches('(').count() };
    depth > MAX_NESTING
}

/// Matching calls itself once for each combinator, so a selector of some thousand of them ended the process (impeccable#156).
const MAX_STEPS: usize = 128;

/// How much there is to look at in a selector: at the element that it is asked for, and at each other that its walks come to. That is no
/// more than one compound with the lists in it, so a long list of selectors with a combinator each is not paid for as a whole on each step.
fn weight(selector: &parser::Selector<Impl>) -> (usize, usize) {
    let (mut own, mut way, mut here, mut walked) = (0, 0, 0, false);
    for component in selector.iter_raw_match_order() {
        match component {
            Component::Combinator(_) => {
                if walked { way = way.max(here) } else { own = here }
                (here, walked) = (0, true);
            }
            Component::Is(list) | Component::Where(list) | Component::Negation(list) => {
                here += 1;
                for (inner, further) in list.slice().iter().map(weight) {
                    here += inner;
                    way = way.max(further);
                }
            }
            // All of it is asked of other elements. This and `:nth-child` look into a cache.
            Component::Has(list) => for (inner, further) in list.iter().map(|relative| weight(&relative.selector)) {
                here += 4;
                way = way.max(inner).max(further);
            },
            Component::Nth(_) => here += 4,
            // A long name or value may be compared byte by byte.
            _ => here += 1 + component.to_css_string().len() / 128,
        }
    }
    if walked { (own, way.max(here)) } else { (here, way) }
}

/// The most combinators that a selector of the list has in a row, with those of a selector in it (`:is`, `:not`, `:has` and the like).
fn steps(list: &[parser::Selector<Impl>]) -> usize {
    let of = |selector: &parser::Selector<Impl>| {
        let (mut own, mut inner) = (0, 0);
        for component in selector.iter_raw_match_order() {
            inner = inner.max(match component {
                Component::Combinator(_) => {
                    own += 1;
                    0
                }
                Component::Is(list) | Component::Where(list) | Component::Negation(list) => steps(list.slice()),
                Component::Has(list) => list.iter().map(|relative| steps(std::slice::from_ref(&relative.selector))).max().unwrap_or(0),
                _ => 0,
            });
        }
        own + inner
    };
    list.iter().map(of).max().unwrap_or(0)
}

/// The steps that the page's selectors may take together: some seconds. One may take half of what is left, so some bad ones do not leave
/// the others without. The [`FREE`] ones do not count.
pub(crate) const MAX_WORK: u64 = 200_000_000;

/// And this many more for each byte of the page, so that a long page may have as many rules as a short one.
pub(crate) const WORK_A_BYTE: u64 = 100;

/// The steps that each selector of a list has for each element, so that a long style sheet on a long page is no slow one. Most need one or
/// two: the element has not the name or the class that they end with. What is not used is gone: saved, it would pay for slow selectors.
const FREE: u64 = 8;

thread_local! {
    /// The steps that the running query has left. Outside of a query with a budget nothing counts.
    static LEFT: Cell<u64> = const { Cell::new(u64::MAX) };
    /// What it pays to go to another element, with the nodes on the way.
    static WAY: Cell<usize> = const { Cell::new(0) };
}

/// Sets the two back at the end of a query, also if that is a panic.
struct Counted;

impl Drop for Counted {
    fn drop(&mut self) {
        LEFT.set(u64::MAX);
        WAY.set(0);
    }
}

/// A step is a node on the way to another element, or some bytes of a long text. A selector in a selector, each with a combinator, takes as
/// many as the depth of the page to the power of its own (impeccable#159).
///
/// False if none are left. The answer is then worth nothing, so the caller does no more work for it. What looks at something long asks
/// with 0 before: a list in `:is()` has no walk that ends it.
fn spend(steps: usize) -> bool {
    let left = LEFT.get().saturating_sub(steps as u64);
    LEFT.set(left);
    left > 0
}

/// The first element of `nodes`. Each node on the way is a step, and with none left there is no element: so each walk ends, and with it
/// the matching, whose answer is then worth nothing.
fn first_element<'a>(nodes: impl Iterator<Item = NodeRef<'a, Node>>) -> Option<El<'a>> {
    if !spend(WAY.get()) {
        return None;
    }
    nodes.inspect(|_| _ = spend(1)).find(|n| n.value().is_element()).map(El)
}

/// A parsed selector list.
#[derive(Debug, Clone)]
pub struct Selector {
    list: SelectorList<Impl>,
    /// What each of the list pays at the element that it is asked for, and to go to another one, with the nodes on the way.
    prices: Vec<(usize, usize)>,
}

/// A selector that css-select would refuse to compile, or one that is nested too deep or has too many steps for a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectorError(pub String);

impl fmt::Display for SelectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unsupported selector: {}", self.0)
    }
}

impl std::error::Error for SelectorError {}

impl Selector {
    /// Parse a selector group; `Err` where css-select would throw, and where it is nested too deep or has too many steps.
    pub fn parse(text: &str) -> Result<Selector, SelectorError> {
        // Asked here too, and not of the style sheets alone: a selector also comes from a string, a `style` attribute, or a wrong split.
        if too_deep(text) {
            return Err(SelectorError(text.to_string()));
        }
        let mut input = cssparser::ParserInput::new(text);
        let mut p = CssParser::new(&mut input);
        SelectorList::parse(&SelParser, &mut p, ParseRelative::No)
            .ok()
            .filter(|list| steps(list.slice()) <= MAX_STEPS)
            .map(|list| Selector { prices: list.slice().iter().map(weight).map(|(own, way)| (own / 2, way.div_ceil(2))).collect(), list })
            .ok_or_else(|| SelectorError(text.to_string()))
    }

    /// What it takes to ask it of one element, where a short selector of a list counts as one.
    pub(crate) fn looks(&self) -> usize {
        self.prices.iter().map(|(own, _)| (*own).max(1)).sum()
    }

    /// The name that an element must have to match, as [`names`] gives it: the id, a class or the tag. None for a list, or without one.
    pub(crate) fn name(&self) -> Option<String> {
        let [one] = self.list.slice() else { return None };
        let last = one.iter_raw_match_order().take_while(|component| !component.is_combinator());
        last.filter_map(|component| match component {
            Component::ID(id) => Some(format!("#{}", id.0)),
            Component::Class(class) => Some(format!(".{}", class.0)),
            Component::LocalName(tag) => Some(tag.lower_name.0.to_ascii_lowercase().to_string()),
            _ => None,
        }).min()
    }

    /// Whether `el` matches any selector in the group.
    pub fn matches(&self, el: &El<'_>) -> bool {
        let mut caches = matching::SelectorCaches::default();
        self.list.slice().iter().any(|one| matches_one(one, el, &mut caches))
    }

    /// The elements of `els` that match, or the first alone. With `work`, `None` if that takes more steps than one query may, or than there
    /// are in it. What the query does not take stays there for the next.
    pub(crate) fn query<'a>(&self, els: impl Iterator<Item = El<'a>>, first: bool, work: Option<&Cell<u64>>) -> Option<Vec<El<'a>>> {
        // One for all elements: it keeps the place that `:nth-child` found, which is else counted again from each of a row of siblings.
        let mut caches = matching::SelectorCaches::default();
        let mut found = Vec::new();
        let _counted = Counted;
        let mut may = work.map_or(0, |work| work.get().div_ceil(2));
        if let Some(work) = work {
            work.set(work.get() - may);
        }
        for el in els {
            // What `:has` found is of no use to the next element, and could take gigabytes.
            caches.relative_selector = Default::default();
            caches.relative_selector_filter_map = Default::default();
            for (one, (own, way)) in self.list.slice().iter().zip(&self.prices) {
                if work.is_some() {
                    LEFT.set(may + FREE);
                    WAY.set(*way);
                    spend(*own);
                }
                let matches = matches_one(one, &el, &mut caches);
                if work.is_some() {
                    let left = LEFT.get();
                    if left == 0 {
                        return None;
                    }
                    may = may.min(left);
                }
                if matches {
                    found.push(el);
                    break;
                }
            }
            if first && !found.is_empty() {
                break;
            }
        }
        if let Some(work) = work {
            work.set(work.get() + may);
        }
        Some(found)
    }
}

fn matches_one(selector: &parser::Selector<Impl>, el: &El<'_>, caches: &mut matching::SelectorCaches) -> bool {
    let mut ctx = MatchingContext::new(
        matching::MatchingMode::Normal,
        None,
        caches,
        matching::QuirksMode::NoQuirks,
        matching::NeedsSelectorFlags::No,
        matching::MatchingForInvalidation::No,
    );
    matching::matches_selector(selector, 0, None, el, &mut ctx)
}

thread_local! {
    static ALIAS_CACHE: RefCell<HashMap<&'static str, Option<Selector>>> = RefCell::new(HashMap::new());
}

fn with_alias<R>(name: &'static str, f: impl FnOnce(Option<&Selector>) -> R) -> R {
    ALIAS_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let entry = cache
            .entry(name)
            .or_insert_with(|| alias_selector(name).and_then(|s| Selector::parse(&s).ok()));
        // Clone out so a nested alias lookup can borrow the cache again.
        let sel = entry.clone();
        drop(cache);
        f(sel.as_ref())
    })
}

/// The names by which a selector can ask for an element.
pub(crate) fn names(element: &scraper::node::Element) -> impl Iterator<Item = String> + '_ {
    let id = element.id().map(|id| format!("#{id}"));
    let classes = element.classes().map(|class| format!(".{class}"));
    id.into_iter().chain(classes).chain([element.name().to_ascii_lowercase()])
}

/// An element handle for selector matching: any element node of the tree.
#[derive(Clone, Copy)]
pub struct El<'a>(pub NodeRef<'a, Node>);

impl fmt::Debug for El<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "El({:?})", self.0.value())
    }
}

impl<'a> El<'a> {
    fn elem(&self) -> &'a scraper::node::Element {
        // Only constructed for element nodes.
        self.0
            .value()
            .as_element()
            .expect("El wraps an element node")
    }

    /// domutils `getText`: text of all descendants (`<br>` reads as `\n`).
    fn get_text(&self) -> String {
        let mut s = String::new();
        for n in self.0.descendants().skip(1) {
            let text = n.value().as_text().map_or(0, |t| t.text.len());
            if !spend(1 + text / 16) {
                break;
            }
            match n.value() {
                Node::Text(t) => s.push_str(&t.text),
                Node::Element(e) if e.name.local.as_ref() == "br" => s.push('\n'),
                _ => {}
            }
        }
        s
    }
}

impl<'a> Element for El<'a> {
    type Impl = Impl;

    fn opaque(&self) -> OpaqueElement {
        OpaqueElement::new(self.0.value())
    }

    fn parent_element(&self) -> Option<Self> {
        first_element(self.0.parent().into_iter())
    }

    fn parent_node_is_shadow_root(&self) -> bool {
        false
    }

    fn containing_shadow_host(&self) -> Option<Self> {
        None
    }

    fn is_pseudo_element(&self) -> bool {
        false
    }

    fn prev_sibling_element(&self) -> Option<Self> {
        first_element(self.0.prev_siblings())
    }

    fn next_sibling_element(&self) -> Option<Self> {
        first_element(self.0.next_siblings())
    }

    fn first_element_child(&self) -> Option<Self> {
        first_element(self.0.children())
    }

    /// Always true: css-select over htmlparser2 has one namespace and
    /// lower-cased tag names, so type and attribute selectors compare in
    /// lower case for SVG content too.
    fn is_html_element_in_html_document(&self) -> bool {
        true
    }

    /// ASCII case-insensitive: htmlparser2 lower-cases every tag name
    /// (`lowerCaseTags`), html5ever keeps SVG names such as `linearGradient`.
    fn has_local_name(&self, name: &CssLocalName) -> bool {
        self.elem().name.local.eq_ignore_ascii_case(&name.0)
    }

    fn has_namespace(&self, namespace: &Namespace) -> bool {
        &self.elem().name.ns == namespace
    }

    fn is_same_type(&self, other: &Self) -> bool {
        self.elem().name == other.elem().name
    }

    fn attr_matches(
        &self,
        ns: &NamespaceConstraint<&Namespace>,
        local_name: &CssLocalName,
        operation: &AttrSelectorOperation<&CssString>,
    ) -> bool {
        // The bytes that are compared, where they can be more than those of the selector: a search in lower case begins again at each byte.
        let bytes = |value: &str| match operation {
            AttrSelectorOperation::WithValue { operator: AttrSelectorOperator::Substring, case_sensitivity, value: part } if *case_sensitivity != CaseSensitivity::CaseSensitive => value.len().saturating_mul(part.0.len()),
            AttrSelectorOperation::WithValue { operator: AttrSelectorOperator::Substring, .. } => value.len(),
            // It is split into its words, which takes longer than to look at a few bytes.
            AttrSelectorOperation::WithValue { operator: AttrSelectorOperator::Includes, .. } => value.len() + 16,
            _ => 0,
        };
        spend(self.elem().attrs.len() / 8) && self.elem().attrs.iter().any(|(key, value)| {
            !matches!(*ns, NamespaceConstraint::Specific(url) if *url != key.ns)
                && local_name.0 == key.local
                && spend(bytes(value).div_ceil(16))
                && operation.eval_str(value)
        })
    }

    fn match_non_ts_pseudo_class(
        &self,
        pc: &PseudoClass,
        context: &mut MatchingContext<'_, Self::Impl>,
    ) -> bool {
        match pc {
            PseudoClass::Dynamic(_) => false,
            // It stands for some thirty parts, which are not in the weight of the selector.
            PseudoClass::Alias(name) => spend(8) && with_alias(name, |sel| match sel {
                // With the caches of the query: `:checked` too asks for the place among its siblings.
                Some(sel) => sel.list.slice().iter().any(|one| matches_one(one, self, context.selector_caches)),
                None => false,
            }),
            PseudoClass::Contains(text) => self.get_text().contains(text.as_str()),
            PseudoClass::IContains(text) => {
                let own = self.get_text();
                // Two strings are made, and other letters than ASCII take much longer than a look at them.
                spend(3 + own.len() / 2) && own.to_lowercase().contains(text.as_str())
            }
            PseudoClass::Lang(code) => {
                // css-select `lang`: walk up to the nearest `lang` attribute
                // and compare language ranges (case-insensitive, `*`
                // wildcards). Simplified to prefix matching on subtags.
                let want = code.as_bytes();
                let mut cur = Some(*self);
                while let Some(el) = cur {
                    if let Some(v) = el.elem().attr("lang") {
                        spend(1 + v.len() / 16);
                        return match want {
                            b"" => v.is_empty(),
                            b"*" => !v.is_empty(),
                            _ => v.as_bytes().split_at_checked(want.len()).is_some_and(|(start, rest)| {
                                start.eq_ignore_ascii_case(want) && matches!(rest, [] | [b'-', ..])
                            }),
                        };
                    }
                    cur = el.parent_element();
                }
                false
            }
        }
    }

    fn match_pseudo_element(
        &self,
        _pe: &PseudoElement,
        _context: &mut MatchingContext<Self::Impl>,
    ) -> bool {
        false
    }

    fn is_link(&self) -> bool {
        false
    }

    fn is_html_slot_element(&self) -> bool {
        false
    }

    fn has_id(&self, id: &CssLocalName, case_sensitivity: CaseSensitivity) -> bool {
        match self.elem().id() {
            Some(val) => case_sensitivity.eq(id.0.as_bytes(), val.as_bytes()),
            None => false,
        }
    }

    fn has_class(&self, name: &CssLocalName, case_sensitivity: CaseSensitivity) -> bool {
        if !spend(0) {
            return false;
        }
        let (mut classes, mut bytes) = (0, 0);
        let has = self.elem().classes().any(|class| {
            classes += 1;
            bytes += if class.len() == name.0.len() { class.len() } else { 0 };
            case_sensitivity.eq(class.as_bytes(), name.0.as_bytes())
        });
        // A few short ones are one look, as a name is.
        spend((8 * classes + bytes + 32) / 64);
        has
    }

    fn has_custom_state(&self, _name: &CssLocalName) -> bool {
        false
    }

    fn imported_part(&self, _: &CssLocalName) -> Option<CssLocalName> {
        None
    }

    fn is_part(&self, _name: &CssLocalName) -> bool {
        false
    }

    /// css-select `:empty`: no element children and only whitespace text
    /// (` \t\r\n`).
    fn is_empty(&self) -> bool {
        spend(0) && self.0.children().all(|c| match c.value() {
            Node::Element(_) => false,
            Node::Text(t) => {
                let blank = t.text.bytes().take_while(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n')).count();
                spend(1 + blank / 16) && blank == t.text.len()
            }
            _ => spend(1),
        })
    }

    /// css-select `:root`: the parent is not an element.
    fn is_root(&self) -> bool {
        self.0.parent().is_some_and(|p| !p.value().is_element())
    }

    fn apply_selector_flags(&self, _flags: matching::ElementSelectorFlags) {}

    fn add_element_unique_hashes(&self, _filter: &mut BloomFilter) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scraper::Html;

    fn first<'a>(html: &'a Html, tag: &str) -> El<'a> {
        let node = html
            .tree
            .root()
            .descendants()
            .find(|n| {
                n.value()
                    .as_element()
                    .is_some_and(|e| e.name.local.as_ref() == tag)
            })
            .unwrap();
        El(node)
    }

    #[test]
    fn pseudo_surface() {
        // impeccable#156: not too many steps, those of a selector in it included. A list is not longer for it.
        let row = |n: usize| format!("i{}", "+i".repeat(n));
        assert!(Selector::parse(&row(128)).is_ok() && Selector::parse(&row(129)).is_err());
        assert!(Selector::parse(&vec![row(100); 9].join(",")).is_ok());
        for (open, more) in [(":is(", 0), (":where(", 0), (":not(", 0), (":has(", 1)] {
            let nested = |n: usize| format!("{} b{open}{})", row(27), row(n));
            assert!(Selector::parse(&nested(100 - more)).is_ok(), "{open}");
            assert!(Selector::parse(&nested(101 - more)).is_err(), "{open}");
        }
        let deep = |n: usize| format!("{}i{}", ":is(".repeat(n), ")".repeat(n));
        assert!(Selector::parse(&deep(64)).is_ok() && Selector::parse(&deep(65)).is_err());
        // Side by side they are not deep, but where the text can be read in two ways each counts.
        let side_by_side = |more: &str| Selector::parse(&format!("i{more}{}", ":not(b)".repeat(65)));
        assert!(side_by_side("").is_ok());
        for more in ["\\69", "\0", "[a='b']", "[a=\"b\"]", "/**/", ":contains(URL(a))"] {
            assert!(side_by_side(more).is_err(), "{more}");
        }
        assert!(Selector::parse(".w-\\[calc\\(1px\\)\\]:not([a='b'])").is_ok());
        assert!(Selector::parse(":nth-child(2n of i)").is_err(), "else `steps` has to look into it");
        assert!(Selector::parse("a:hover").is_ok());
        assert!(Selector::parse("a:focus").is_err());
        assert!(Selector::parse("a::before").is_err());
        assert!(Selector::parse("input:disabled").is_ok());
        assert!(Selector::parse(":is(a, :focus)").is_err());
        assert!(Selector::parse("[class*=\"badge\" i]").is_ok());
        assert!(Selector::parse("li:not(:last-child)").is_ok());
        assert!(Selector::parse(":matches(a, b)").is_ok());
        assert!(Selector::parse("p:contains(hello world)").is_ok());
    }

    #[test]
    fn matches_dom() {
        let html = Html::parse_document(
            "<html><body><input type=text disabled><a href=x>y</a><p>hello world</p></body></html>",
        );
        let input = first(&html, "input");
        assert!(Selector::parse(":disabled").unwrap().matches(&input));
        assert!(!Selector::parse(":enabled").unwrap().matches(&input));
        assert!(Selector::parse("input:not(:hover)")
            .unwrap()
            .matches(&input));
        assert!(!Selector::parse("input:hover").unwrap().matches(&input));
        let a = first(&html, "a");
        assert!(Selector::parse(":link").unwrap().matches(&a));
        assert!(Selector::parse("a:any-link").unwrap().matches(&a));
        let p = first(&html, "p");
        assert!(Selector::parse("p:contains(\"lo wo\")")
            .unwrap()
            .matches(&p));
        assert!(Selector::parse("p:icontains(HELLO)").unwrap().matches(&p));
        assert!(Selector::parse("html:root")
            .unwrap()
            .matches(&first(&html, "html")));
        assert!(!Selector::parse(":root").unwrap().matches(&p));
        assert!(Selector::parse("body > p").unwrap().matches(&p));
        assert!(Selector::parse("body:has(> p)")
            .unwrap()
            .matches(&first(&html, "body")));
    }

    /// impeccable#159: a list in `:is()` has no walk that ends it, so with no steps left each look at something long has to say no by itself.
    #[test]
    fn nothing_long_is_looked_at_without_steps() {
        let html = Html::parse_document("<html><body><i class='a b'></i></body></html>");
        let (i, _counted) = (first(&html, "i"), Counted);
        for (selector, spent) in [(".b", false), (":empty", false), ("[class~=b]", false), ("i", true)] {
            let selector_of = Selector::parse(selector).unwrap();
            LEFT.set(100);
            assert!(selector_of.matches(&i), "{selector}");
            LEFT.set(0);
            assert_eq!(selector_of.matches(&i), spent, "{selector}");
        }
    }

    /// impeccable#159: what a query may ask the tree is bounded, whichever way the selector goes through it.
    #[test]
    fn a_query_ends_when_its_steps_do() {
        let elements = |html: &Html| html.tree.root().descendants().filter(|n| n.value().is_element()).map(|n| n.id()).collect::<Vec<_>>();
        let query = |html: &Html, selector: &str, work: &Cell<u64>| {
            let all = elements(html);
            let found = Selector::parse(selector).unwrap().query(all.iter().map(|id| El(html.tree.get(*id).unwrap())), false, Some(work));
            found.map(|found| found.len())
        };
        let page = |body: &str| Html::parse_document(&format!("<html><body>{body}</body></html>"));
        let nested = |n: usize| format!("{}q i{}", ":is(".repeat(n), ") i".repeat(n));
        let words = "word ".repeat(2_000);
        let classes: String = (0..2_000).map(|i| format!(" c{i}")).collect();
        let list = |one: &str, n: usize| format!(":is({}b) i", format!("{one},").repeat(n));
        let long = "a".repeat(20_000);
        let below = |attributes: &str| format!("<i {attributes}>{}", "<i></i>".repeat(60));
        let attributes: String = (0..2_000).map(|i| format!(" a{i}")).collect();
        for (selector, body) in [
            (nested(60).as_str(), "<i>".repeat(60)),
            // Only the deepest element is a `b`: the steps end in its match, not between one element and the next.
            (&format!("{} b", nested(60)), "<i>".repeat(60) + "<b>"),
            ("q ~ i", "<i></i>".repeat(1_000)),
            ("i:has(~ q)", "<i></i>".repeat(1_000)),
            ("i:has(q)", "<i>".repeat(400)),
            ("i:contains(none)", format!("{}{words}", "<i>".repeat(200))),
            ("i:contains(none)", format!("{}{}", "<i>".repeat(100), "<br>".repeat(1_000))),
            ("i:icontains(none)", format!("<i>{}</i>", words.repeat(12))),
            ("i + i", "<i></i><!-- -->".repeat(2) + &"<!-- -->".repeat(100_000) + "<i></i>"),
            ("i:empty", format!("<i>{}</i>", "<!-- -->".repeat(100_000))),
            (&list("[q]", 200), below(&attributes)),
            (&format!("{}q i", "i ".repeat(100)), "<i>".repeat(400)),
            // At each element on the way it may look at all of a long selector.
            (&list("b", 300), "<i>".repeat(60)),
            (&list(".b", 300), "<i class=c>".repeat(60)),
            (&format!(":is({})", list("b", 300)), "<i>".repeat(60)),
            (&list(":not(*)", 300), "<i>".repeat(60)),
            (&list(":is(b)", 300), "<i>".repeat(60)),
            (&format!("i:has(:is({}b))", "b,".repeat(300)), "<i>".repeat(60)),
            (&list(":nth-child(9)", 100), "<i>".repeat(60)),
            (&list(":disabled", 16), "<i>".repeat(60)),
            (&format!("i:active, {}", list("b", 300)), "<i>".repeat(60)),
            (&format!("{long} i"), "<i>".repeat(60)),
            // One look at something long.
            (&list(".q", 100), below(&format!("class='{classes}'"))),
            (&format!(".{long}b i"), below(&format!("class='{}'", (0..80).map(|i| format!("{}{:02} ", &long[1..], i)).collect::<String>()))),
            ("i:empty", format!("<i>{}</i>", " ".repeat(2_000_000))),
            ("i:lang(q)", below(&format!("lang='{long}'"))),
            ("[a~=q]", below(&format!("a='{}'", "a ".repeat(1_000_000)))),
            ("[a*=q]", below(&format!("a='{}'", "a".repeat(2_000_000)))),
            (&format!("[a*={}b i]", "a".repeat(1_000)), below(&format!("a='{}'", "a".repeat(2_000)))),
        ] {
            let html = page(&body);
            let (work, start) = (Cell::new(100_000), &selector[..selector.len().min(20)]);
            assert_eq!((query(&html, selector, &work), work.get()), (None, 50_000), "{start}");
            assert_eq!((LEFT.get(), WAY.get()), (u64::MAX, 0));
            work.set(0);
            // What takes no more than it earns is still answered, and outside of a query nothing counts.
            assert_eq!(query(&html, "body", &work), Some(1), "{start}");
            assert_eq!(query(&html, &format!("{}body", "h1,".repeat(200)), &work), Some(1), "{start}");
            assert_eq!((LEFT.get(), WAY.get()), (u64::MAX, 0));
        }
        // The place among the siblings is counted once for a row, also where it is asked for by `:checked`.
        assert_eq!(query(&page(&format!("<select>{}</select>", "<option>x</option>".repeat(2_000))), "option:checked", &Cell::new(100_000)), Some(1));
        // Rules that take some more than they earn, each on its own no slow one.
        let (html, work) = (page(&format!("{}{}", "<i>".repeat(40), "<b></b>".repeat(200))), Cell::new(40_000));
        assert_eq!(query(&html, "q b", &work), Some(0));
        assert!((0..9).any(|_| query(&html, "q b", &work).is_none()));
        // Free steps that a rule does not use are not saved, for the next rule or for the next of its list.
        for left in [0, 30_000, MAX_WORK] {
            work.set(left);
            assert_eq!((query(&html, "b", &work), work.get()), (Some(200), left));
        }
        work.set(20_000);
        assert_eq!(query(&html, &format!("{}q b, q i b", "a,".repeat(5_000)), &work), None);
        // One with an answer pays too: 60 elements, with 60 ancestors at most, each asked for some things.
        let work = Cell::new(400_000);
        assert_eq!(query(&page(&"<i>".repeat(60)), ":is(q i) i", &work), Some(0));
        assert!((200_000..380_000).contains(&work.get()), "{}", work.get());
        // A list has as many free steps as the rules that it stands for.
        let deep = page(&format!("<nav>{}<p><b>x</b>", "<div class=a>".repeat(400)));
        assert_eq!(query(&deep, &format!("{}p > b", "q > b,".repeat(400)), &Cell::new(0)), Some(1));
        // The first match ends a query that asks for one.
        let work = Cell::new(0);
        let html = page(&"<i></i>".repeat(3));
        let all = elements(&html);
        let first = Selector::parse("i").unwrap().query(all.iter().map(|id| El(html.tree.get(*id).unwrap())), true, Some(&work)).unwrap();
        assert!(first.len() == 1 && first[0].opaque() == El(html.tree.get(all[3]).unwrap()).opaque());
        // Ordinary selectors on long and on deep pages take little, and a count of siblings is kept from one element to the next.
        let rows = page(&"<li class=a><b>x</b></li>\n".repeat(20_000));
        let work = Cell::new(400_000);
        for (html, selector, found) in [
            (&rows, "li:nth-child(2n)", 10_000),
            (&rows, "li:nth-last-of-type(2n+1):not(:hover) > b", 10_000),
            (&rows, "li + li b, li ~ li", 39_998),
            (&rows, "li:has(> b)", 20_000),
            (&deep, "nav .a p > b", 1),
            (&deep, ":is(:is(nav .a) .a) p", 1),
        ] {
            assert_eq!(query(html, selector, &work), Some(found), "{selector}");
        }
        assert!(work.get() > 0, "{}", work.get());
        // Nested CSS, written out: each of the list goes its own way, and pays there for one name and not for all of the list.
        let list: Vec<_> = (0..30).map(|i| format!(".t{i} b")).collect();
        let cells = page(&format!("{}<p class=t29>{}", "<div>".repeat(3), "<b></b>".repeat(1_000)));
        for (selector, most) in [(format!(":is({})", list.join(",")), 700_000), (list.join(","), 250_000)] {
            work.set(4_000_000);
            assert_eq!(query(&cells, &selector, &work), Some(1_000));
            assert!(work.get() >= 4_000_000 - most, "{}", work.get());
        }
        // So does what is asked of the element alone, and a step to another element is two.
        for (selector, least) in [(format!("b{}", ":not(#q)".repeat(100)), 90_000), ("q b".to_string(), 5_000)] {
            work.set(4_000_000);
            assert!(query(&cells, &selector, &work).is_some() && work.get() <= 4_000_000 - least, "{}", work.get());
        }
        // What costs more than a look at a name has its price also where it is short.
        let below = Html::parse_document(&format!("<html lang=x><body lang=x><i lang=x a='c c c c c c c' class='aaaaaaaa1 aaaaaaaa2 aaaaaaaa3 aaaaaaaa4 aaaaaaaa5 aaaaaaaa6 aaaaaaaa7'>{}", "<b></b>".repeat(100)));
        let spent = |selector: &str| {
            work.set(4_000_000);
            assert_eq!(query(&below, &format!(":is({}h1) b", format!("{selector},").repeat(100)), &work), Some(0));
            4_000_000 - work.get()
        };
        let name = spent("q");
        assert!(spent(".aaaaaaaaz") >= name + 100 * 100);
        for selector in [":lang(q)", "[a~=q]", "[a*=q]", "[a*=q i]"] {
            assert!(spent(selector) >= name + 100 * 100, "{selector}: {} and {name}", spent(selector));
        }
    }

    #[test]
    fn lang_takes_a_language_with_its_regions() {
        let html = Html::parse_document("<html lang=EN-us><body><p lang=english></p><b lang=''></b><i lang=en></i></body></html>");
        let found = |selector: &str| ["html", "body", "p", "b", "i"].into_iter().filter(|name| Selector::parse(selector).unwrap().matches(&first(&html, name))).collect::<Vec<_>>();
        assert_eq!(found(":lang(en)"), ["html", "body", "i"]);
        assert_eq!(found(":lang(En-US)"), ["html", "body"]);
        assert_eq!(found(":lang(q)"), [""; 0]);
    }
}
