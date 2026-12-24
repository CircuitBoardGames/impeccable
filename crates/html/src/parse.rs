//! html5ever with a budget. For each `<div>`, and each other tag that closes an open `<p>`, the parser walks its stack of open elements to
//! the top, so a file of nested `<div>` took the square of its depth: minutes for some hundred kilobytes (impeccable#155). Chrome keeps the
//! answer on the stack; html5ever, up to 0.40.1, does not. Each step of such a walk asks the sink for the name of an element, or whether
//! two are the same, so the sink counts them, and a source that asks for too many is read no further.

use ego_tree::NodeId;
use html5ever::interface::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{Attribute, ParseOpts, QualName};
use scraper::{Html, HtmlTreeSink};
use std::borrow::Cow;
use std::cell::{Cell, Ref};

/// Some seconds of walks: 14,000 nested `<div>` take this many steps.
const MAX_STEPS: usize = 200_000_000;

/// And this many more for each byte, so that no file is too long. A page of rows that are each 200 deep takes 9 a byte, one of 20 takes 2.
const STEPS_A_BYTE: usize = 20;

/// The source goes to the parser in pieces of this many bytes, with a look at the budget before each.
const PIECE: usize = 1024;

struct Counted {
    sink: HtmlTreeSink,
    steps: Cell<usize>,
}

/// The tree of `source`, and whether the budget was too small for all of it.
pub(crate) fn parse_within_budget(source: &str, opts: ParseOpts) -> (Html, bool) {
    parse_within(source, opts, MAX_STEPS)
}

fn parse_within(source: &str, mut opts: ParseOpts, max_steps: usize) -> (Html, bool) {
    // html5ever would take a U+FEFF from the start of each piece, not of the first alone.
    opts.tokenizer.discard_bom = false;
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let sink = Counted { sink: HtmlTreeSink::new(Html::new_document()), steps: Cell::new(0) };
    let max_steps = max_steps + STEPS_A_BYTE * source.len();
    let mut parser = html5ever::parse_document(sink, opts);
    let mut rest = source;
    while !rest.is_empty() && parser.tokenizer.sink.sink.steps.get() <= max_steps {
        let (piece, after) = rest.split_at(rest.floor_char_boundary(PIECE));
        parser.process(StrTendril::from(piece));
        rest = after;
    }
    (parser.finish(), !rest.is_empty())
}

/// All as `HtmlTreeSink` does it.
impl TreeSink for Counted {
    type Handle = NodeId;
    type Output = Html;
    type ElemName<'a> = Ref<'a, QualName>;

    fn elem_name<'a>(&'a self, target: &'a NodeId) -> Ref<'a, QualName> {
        self.steps.set(self.steps.get() + 1);
        self.sink.elem_name(target)
    }
    fn finish(self) -> Html {
        self.sink.finish()
    }
    fn parse_error(&self, msg: Cow<'static, str>) {
        self.sink.parse_error(msg)
    }
    fn set_quirks_mode(&self, mode: QuirksMode) {
        self.sink.set_quirks_mode(mode)
    }
    fn get_document(&self) -> NodeId {
        self.sink.get_document()
    }
    fn same_node(&self, x: &NodeId, y: &NodeId) -> bool {
        self.steps.set(self.steps.get() + 1);
        self.sink.same_node(x, y)
    }
    fn create_element(&self, name: QualName, attrs: Vec<Attribute>, flags: ElementFlags) -> NodeId {
        self.sink.create_element(name, attrs, flags)
    }
    fn create_comment(&self, text: StrTendril) -> NodeId {
        self.sink.create_comment(text)
    }
    fn create_pi(&self, target: StrTendril, data: StrTendril) -> NodeId {
        self.sink.create_pi(target, data)
    }
    fn append_doctype_to_document(&self, name: StrTendril, public_id: StrTendril, system_id: StrTendril) {
        self.sink.append_doctype_to_document(name, public_id, system_id)
    }
    fn append(&self, parent: &NodeId, child: NodeOrText<NodeId>) {
        self.sink.append(parent, child)
    }
    fn append_before_sibling(&self, sibling: &NodeId, new_node: NodeOrText<NodeId>) {
        self.sink.append_before_sibling(sibling, new_node)
    }
    fn append_based_on_parent_node(&self, element: &NodeId, prev_element: &NodeId, child: NodeOrText<NodeId>) {
        self.sink.append_based_on_parent_node(element, prev_element, child)
    }
    fn remove_from_parent(&self, target: &NodeId) {
        self.sink.remove_from_parent(target)
    }
    fn reparent_children(&self, node: &NodeId, new_parent: &NodeId) {
        self.sink.reparent_children(node, new_parent)
    }
    fn add_attrs_if_missing(&self, target: &NodeId, attrs: Vec<Attribute>) {
        self.sink.add_attrs_if_missing(target, attrs)
    }
    fn get_template_contents(&self, target: &NodeId) -> NodeId {
        self.sink.get_template_contents(target)
    }
    fn mark_script_already_started(&self, node: &NodeId) {
        self.sink.mark_script_already_started(node)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_is_read_until_the_budget_is_spent() {
        let count = |html: &Html| html.tree.nodes().count();
        let read = |source: &str, steps: usize| parse_within(source, ParseOpts::default(), steps);
        // Not nested, some 1,400 pieces: what its bytes give is enough to read all of it, and it is the tree that one piece gives.
        let flat = "<ul><li class='ä'>a &amp; b\r\n<p>c<!-- d --></ul><table><tr><td>é</table>".repeat(20_000);
        let (html, cut) = read(&flat, 0);
        assert!(!cut);
        assert!(html == html5ever::parse_document(HtmlTreeSink::new(Html::new_document()), ParseOpts::default()).one(&*flat));
        // Nested `<span>` ask for no walk, nested `<div>` do.
        let (_, cut) = read(&"<span>".repeat(20_000), 1_000_000);
        assert!(!cut);
        let (html, cut) = read(&"<div>".repeat(20_000), 1_000_000);
        assert!(cut);
        assert!((1_500..3_000).contains(&count(&html)), "{}", count(&html));
        // The deep part costs nothing, and each `<hr>` in it a whole walk: the next look at the budget is not far.
        let (html, cut) = read(&("<q>".repeat(20_000) + &"<hr>".repeat(3_000)), 0);
        assert!(cut && count(&html) < 20_600, "{}", count(&html));
        // Only the first character of a file is a byte order mark.
        let (html, _) = read(&"\u{feff}".repeat(5_000), 0);
        assert_eq!(html.root_element().text().map(|text| text.chars().count()).sum::<usize>(), 4_999);
    }
}
