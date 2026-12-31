//! html5ever with a budget. For each `<div>`, and each other tag that closes an open `<p>`, the parser walks its stack of open elements to
//! the top, so a file of nested `<div>` took the square of its depth: minutes for some hundred kilobytes (impeccable#155). Chrome keeps the
//! answer on the stack; html5ever, up to 0.40.1, does not. Each step of such a walk asks the sink for the name of an element, or whether
//! two are the same, so the sink counts them, and a source that asks for too many is read no further.
//!
//! Three more things make a small file a big one (impeccable#160). Each `<p>` opens all formatting tags again that are not closed, so the
//! sink counts what is made. A new formatting tag is compared with each that is open, and each attribute with those before it in its tag:
//! no call to the sink tells of these, so they are put on the same budget by what the sink and the source show.

use crate::dom::Lines;
use ego_tree::NodeId;
use html5ever::interface::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{Attribute, ParseOpts, QualName};
use scraper::{Html, HtmlTreeSink};
use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

/// Some seconds of walks: 14,000 nested `<div>` take this many steps.
const MAX_STEPS: usize = 200_000_000;

/// And this many more for each byte, so that no file is too long. A page of rows that are each 200 deep takes 9 a byte, one of 20 takes 2.
const STEPS_A_BYTE: usize = 20;

/// The elements that a page may have beyond those of its tags: what the parser makes again. Each takes some 8 KB with its styles.
const MAX_MADE: usize = 100_000;

/// This many bytes of attributes count as an element: a class has a place in the index, and a property in a `style` has a style.
const ATTRIBUTE_BYTES: usize = 200;

/// The source goes to the parser in pieces of this many bytes, with a look at the budget before each. One `<p>x` can make as many elements
/// as there are formatting tags in the file, so there are not many in a piece.
const PIECE: usize = 16;

#[derive(Clone, Copy, Default)]
struct Open {
    /// The formatting elements from here to the top that html5ever has in its list, what a look at all of them costs, and the last one.
    formatting: usize,
    look: usize,
    last: Option<usize>,
}

struct Entry {
    kind: u64,
    above: Option<usize>,
}

struct Counted<'s> {
    sink: HtmlTreeSink,
    lines: Lines<'s>,
    steps: Cell<usize>,
    /// How often something was put in the tree.
    calls: Cell<usize>,
    /// The elements that were made, with the size of their attributes.
    made: Cell<usize>,
    /// For the elements in a formatting element, and those themselves.
    open: RefCell<HashMap<NodeId, Open>>,
    list: RefCell<Vec<Entry>>,
}

impl Counted<'_> {
    fn parent(&self, node: &NodeId) -> Option<NodeId> {
        self.sink.0.borrow().tree.get(*node)?.parent().map(|parent| parent.id())
    }

    /// html5ever compared `child` with each formatting tag in its list, if it is one: the attributes of both were copied and sorted for it.
    /// Of one kind it keeps three in the list, however many are open.
    fn count_open(&self, parent: Option<NodeId>, child: &NodeOrText<NodeId>) {
        let NodeOrText::AppendNode(child) = child else { return };
        let above = parent.and_then(|parent| self.open.borrow().get(&parent).copied()).unwrap_or_default();
        let html = self.sink.0.borrow();
        let tag = html.tree.get(*child).and_then(|node| node.value().as_element()).filter(|element| {
            matches!(element.name(), "a" | "b" | "big" | "code" | "em" | "font" | "i" | "nobr" | "s" | "small" | "strike" | "strong" | "tt" | "u")
        });
        let mut here = above;
        if let Some(element) = tag {
            let mut hash = DefaultHasher::new();
            (&element.name.local, &element.attrs).hash(&mut hash);
            let (kind, look) = (hash.finish(), 2 * (1 + element.attrs.len()));
            let mut list = self.list.borrow_mut();
            let (mut next, mut same) = (above.last, 0);
            while let Some(entry) = next.map(|i| &list[i]) {
                same += usize::from(entry.kind == kind);
                next = entry.above;
            }
            self.steps.set(self.steps.get() + above.look + above.formatting * look);
            if same < 3 {
                list.push(Entry { kind, above: above.last });
                here = Open { formatting: above.formatting + 1, look: above.look + look, last: Some(list.len() - 1) };
            }
        }
        if here.formatting > 0 {
            self.open.borrow_mut().insert(*child, here);
        }
    }
}

/// Where the source is in a tag, as the tokenizer reads it. It says nothing to the sink before the `>`, and compares each attribute with all
/// before it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Tag {
    #[default]
    Outside,
    /// After a `<`.
    Start,
    /// After `<!`, and after `<!-`.
    Bang,
    Dash,
    /// In what ends with the next `>`.
    Other,
    /// In a comment, after this many `-`. It ends with `-->`, also with `--!>`.
    Comment(u8),
    /// At the start of a comment, after this many more `-`: a `>` ends it here too.
    CommentStart(u8),
    /// In a comment, after `--!`.
    CommentBang,
    /// In the name of the tag.
    Opening,
    /// Where the next attribute begins, with any character: `=` too.
    Between,
    Name,
    /// After a name and a space: a `=` still belongs to it.
    AfterName,
    Equals,
    Value,
    Quoted(u8),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Attributes {
    tag: Tag,
    count: usize,
}

/// The places in the source that the tokenizer can be at. After a call to the sink it is outside of a tag, but where in the piece that was
/// is not told, and a wrong guess could hide a long tag: so each `<` of the piece begins a reading of its own. All but the right one end
/// with the next call, and only a tag or a comment is long without one.
struct Readings(Vec<Attributes>);

impl Readings {
    /// The steps that the attributes of `piece` take, by the reading that finds the most.
    fn read(&mut self, piece: &str, called: bool) -> usize {
        let mut steps = 0;
        if called {
            self.0.clear();
            for (at, _) in piece.match_indices('<') {
                let mut reading = Attributes::default();
                steps = steps.max(reading.read(&piece[at..]));
                self.0.push(reading);
            }
            // Or the next one is the first of a later piece.
            self.0.push(Attributes::default());
        } else {
            for reading in &mut self.0 {
                steps = steps.max(reading.read(piece));
            }
        }
        // Of two at the same place the one with more attributes is enough.
        self.0.sort_unstable_by_key(|reading| std::cmp::Reverse(reading.count));
        let mut seen = Vec::new();
        self.0.retain(|reading| !seen.contains(&reading.tag) && { seen.push(reading.tag); true });
        steps
    }
}

impl Attributes {
    /// The steps that the attributes of `piece` take.
    fn read(&mut self, piece: &str) -> usize {
        let mut steps = 0;
        for byte in piece.bytes() {
            let space = byte.is_ascii_whitespace();
            self.tag = match (self.tag, byte) {
                (Tag::Outside, b'<') => Tag::Start,
                (Tag::Outside, _) => Tag::Outside,
                (Tag::Start, b'/') => Tag::Start,
                (Tag::Start, _) if byte.is_ascii_alphabetic() => {
                    self.count = 0;
                    Tag::Opening
                }
                (Tag::Start, b'<') => Tag::Start,
                (Tag::Start, b'!') => Tag::Bang,
                (Tag::Start, b'?') => Tag::Other,
                (Tag::Start, _) => Tag::Outside,
                (Tag::Bang, b'-') => Tag::Dash,
                (Tag::Dash, b'-') => Tag::CommentStart(0),
                (Tag::CommentStart(0), b'-') => Tag::CommentStart(1),
                (Tag::CommentStart(1), b'-') => Tag::Comment(2),
                (Tag::CommentStart(_), b'>') => Tag::Outside,
                (Tag::CommentStart(_), _) => Tag::Comment(0),
                (Tag::Comment(dashes), b'-') => Tag::Comment(2.min(dashes + 1)),
                (Tag::Comment(2), b'!') => Tag::CommentBang,
                (Tag::CommentBang, b'>') => Tag::Outside,
                (Tag::CommentBang, b'-') => Tag::Comment(1),
                (Tag::CommentBang, _) => Tag::Comment(0),
                (Tag::Comment(2), b'>') => Tag::Outside,
                (Tag::Comment(_), _) => Tag::Comment(0),
                (Tag::Quoted(quote), _) if byte == quote => Tag::Between,
                (Tag::Quoted(_), _) => self.tag,
                (_, b'>') => Tag::Outside,
                (Tag::Bang | Tag::Dash | Tag::Other, _) => Tag::Other,
                (Tag::Equals, b'"' | b'\'') => Tag::Quoted(byte),
                (Tag::Equals, _) if space => Tag::Equals,
                (Tag::Equals, _) => Tag::Value,
                (Tag::Name | Tag::AfterName, b'=') => Tag::Equals,
                (Tag::Name | Tag::AfterName, _) if space => Tag::AfterName,
                (Tag::Opening | Tag::Between | Tag::Value, _) if space => Tag::Between,
                (Tag::Opening | Tag::Between | Tag::Name | Tag::AfterName, b'/') => Tag::Between,
                (Tag::Between | Tag::AfterName, _) => {
                    self.count += 1;
                    steps += self.count / 4;
                    Tag::Name
                }
                (tag, _) => tag,
            };
        }
        steps
    }
}

/// The tree of `source`, the line of each element, and whether the budget was too small for all of it.
pub(crate) fn parse_within_budget(source: &str, opts: ParseOpts) -> (Html, HashMap<NodeId, u32>, bool) {
    parse_within(source, opts, MAX_STEPS)
}

/// The most tags that can end in this piece: one can have begun before it.
fn tags(piece: &str) -> usize {
    let begin = piece.as_bytes().windows(2).filter(|two| two[0] == b'<' && (two[1] == b'/' || two[1].is_ascii_alphabetic())).count();
    piece.matches('>').count().min(begin + 1)
}

fn parse_within(source: &str, mut opts: ParseOpts, max_steps: usize) -> (Html, HashMap<NodeId, u32>, bool) {
    // html5ever would take a U+FEFF from the start of each piece, not of the first alone.
    opts.tokenizer.discard_bom = false;
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let sink = Counted { sink: HtmlTreeSink::new(Html::new_document()), lines: Lines::new(source), steps: Cell::new(0), calls: Cell::new(0), made: Cell::new(0), open: RefCell::default(), list: RefCell::default() };
    let (max_steps, max_made) = (max_steps + STEPS_A_BYTE * source.len(), MAX_MADE + source.len() / ATTRIBUTE_BYTES);
    let mut parser = html5ever::parse_document(sink, opts);
    let (mut rest, mut readings, mut again) = (source, Readings(vec![Attributes::default()]), 0);
    loop {
        let sink = &parser.tokenizer.sink.sink;
        if rest.is_empty() || sink.steps.get() > max_steps || again > max_made {
            break;
        }
        let (piece, after) = rest.split_at(rest.floor_char_boundary(PIECE));
        let (calls, made) = (sink.calls.get(), sink.made.get());
        parser.process(StrTendril::from(piece));
        let sink = &parser.tokenizer.sink.sink;
        let steps = readings.read(piece, sink.calls.get() != calls);
        sink.steps.set(sink.steps.get() + steps);
        // A tag makes its element where it ends. What else is made has no tag of its own.
        again += (sink.made.get() - made).saturating_sub(tags(piece));
        rest = after;
    }
    let (html, lines) = parser.finish();
    (html, lines, !rest.is_empty())
}

/// All as `HtmlTreeSink` does it.
impl TreeSink for Counted<'_> {
    type Handle = NodeId;
    type Output = (Html, HashMap<NodeId, u32>);
    type ElemName<'a> = Ref<'a, QualName> where Self: 'a;

    fn elem_name<'a>(&'a self, target: &'a NodeId) -> Ref<'a, QualName> {
        self.steps.set(self.steps.get() + 1);
        self.sink.elem_name(target)
    }
    fn finish(self) -> Self::Output {
        (self.sink.finish(), self.lines.into_inner())
    }
    fn set_current_line(&self, line: u64) {
        self.lines.set_current(line);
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
        self.calls.set(self.calls.get() + 1);
        let bytes: usize = attrs.iter().map(|attr| 16 + attr.name.local.len() + attr.value.len()).sum();
        self.made.set(self.made.get() + 1 + bytes / ATTRIBUTE_BYTES);
        let id = self.sink.create_element(name.clone(), attrs, flags);
        self.lines.record(id, &name);
        id
    }
    fn create_comment(&self, text: StrTendril) -> NodeId {
        self.calls.set(self.calls.get() + 1);
        self.sink.create_comment(text)
    }
    fn create_pi(&self, target: StrTendril, data: StrTendril) -> NodeId {
        self.sink.create_pi(target, data)
    }
    fn append_doctype_to_document(&self, name: StrTendril, public_id: StrTendril, system_id: StrTendril) {
        self.sink.append_doctype_to_document(name, public_id, system_id)
    }
    fn append(&self, parent: &NodeId, child: NodeOrText<NodeId>) {
        self.calls.set(self.calls.get() + 1);
        self.count_open(Some(*parent), &child);
        self.sink.append(parent, child)
    }
    fn append_before_sibling(&self, sibling: &NodeId, new_node: NodeOrText<NodeId>) {
        self.calls.set(self.calls.get() + 1);
        self.count_open(self.parent(sibling), &new_node);
        self.sink.append_before_sibling(sibling, new_node)
    }
    fn append_based_on_parent_node(&self, element: &NodeId, prev_element: &NodeId, child: NodeOrText<NodeId>) {
        self.calls.set(self.calls.get() + 1);
        // What is in a `<table>` and not in a cell of it goes before it.
        self.count_open(self.parent(element).or(Some(*prev_element)), &child);
        self.sink.append_based_on_parent_node(element, prev_element, child)
    }
    fn remove_from_parent(&self, target: &NodeId) {
        self.sink.remove_from_parent(target)
    }
    fn reparent_children(&self, node: &NodeId, new_parent: &NodeId) {
        self.sink.reparent_children(node, new_parent)
    }
    fn add_attrs_if_missing(&self, target: &NodeId, attrs: Vec<Attribute>) {
        // Each is put in its place in a sorted row. `<html>` can come again and again with others.
        let before = self.sink.0.borrow().tree.get(*target).and_then(|node| node.value().as_element()).map_or(0, |element| element.attrs.len());
        self.steps.set(self.steps.get() + attrs.len() * (before + attrs.len()) / 8);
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

    fn count(html: &Html) -> usize {
        html.tree.nodes().count()
    }

    fn read(source: &str, steps: usize) -> (Html, bool) {
        let (html, _, cut) = parse_within(source, ParseOpts::default(), steps);
        (html, cut)
    }

    fn bold(n: usize) -> String {
        (0..n).map(|i| format!("<b a{i}>")).collect()
    }

    #[test]
    fn a_source_is_read_until_the_budget_is_spent() {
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

    #[test]
    fn what_is_made_again_is_bounded() {
        // Formatting tags that are not closed are made again in each `<p>`. Closed, or not so many, they are read to the end.
        let (html, cut) = read(&format!("<p>{}{}", bold(1_000), "<p>x".repeat(2_000)), usize::MAX / 2);
        assert!(cut && count(&html) < 150_000, "{}", count(&html));
        // What is made again has to fit, whatever else is in the file, and what has a tag of its own does not count.
        let made = |rest: &str, pad: &str| count(&read(&format!("<p>{}{}<!--{pad}-->", bold(100), rest.repeat(3_000)), usize::MAX / 2).0);
        let (alone, padded, signs) = (made("<p>x", ""), made("<p>x", &"x".repeat(2_000_000)), made("<p>x>>>>>>>>>>>>", ""));
        assert!((100_000..130_000).contains(&alone) && padded < alone + 25_000 && signs < alone + 10_000, "{alone} {padded} {signs}");
        assert!(!read(&"<p>".repeat(150_000), 0).1);
        let (_, cut) = read(&("<p><b><i><font color=red>some text".repeat(5_000) + &"<p><b a=1>some text</b>".repeat(5_000)), 5_000_000);
        assert!(!cut);
        // Long attributes are made again too.
        let words: String = (0..5_000).map(|i| format!("a{i} ")).collect();
        let (html, cut) = read(&format!("<p><b class='{words}'>{}", "<p>x".repeat(10_000)), MAX_STEPS);
        assert!(cut && count(&html) < 4_000, "{}", count(&html));
    }

    #[test]
    fn open_formatting_tags_are_compared_with_a_new_one() {
        // Old pages open one for each line, and never close it.
        for line in ["<font size=2 color=red>some text that is long enough<br>\n", "<p><font size=2 color=red>some text that is long enough\n"] {
            assert!(!read(&line.repeat(20_000), MAX_STEPS).1, "{line}");
        }
        let links: String = (0..8_000).map(|i| format!("<font size=2 color=red><a href=\"page{i}.html\">Page {i}</a> some text here<br>\n")).collect();
        assert!(!read(&links, 0).1);
        // Three of a kind stay in the list, and the kinds with many attributes are not made cheaper by those with none.
        let many: String = (0..100).map(|i| format!(" a{i}")).collect();
        let fonts: String = (0..100).map(|i| format!("<font z{i}{many}>")).collect();
        let (html, cut) = read(&format!("{}{fonts}{}", "<b>".repeat(10_000), "<font>".repeat(5_000)), 10_000_000);
        assert!(cut && count(&html) < 11_500, "{}", count(&html));
        let colours: String = (0..1_500).map(|i| format!("<p><font color=#ff000{}>Bob: hello there\n", i % 10)).collect();
        assert!(!read(&colours, MAX_STEPS).1);
        // One that is new is compared with each that is open.
        let (html, cut) = read(&bold(20_000), 1_000_000);
        assert!(cut && (500..1_500).contains(&count(&html)), "{}", count(&html));
        // Three of a kind are three to compare with: 100 kinds of three take some 3.9 million steps, once each some 1.3 million.
        let threes: String = (0..100).map(|i| format!("<b a{i}>").repeat(3)).collect();
        assert!(read(&(threes + &"<b></b>".repeat(2_000)), 2_000_000).1);
        assert!(!read(&(bold(100) + &"<b></b>".repeat(2_000)), 2_000_000).1);
        // In a table too, where each goes before it: some 2,000 of them fit.
        let (html, cut) = read(&format!("{}<table>{}", bold(200), "<b></b>".repeat(20_000)), 0);
        assert!(cut && count(&html) < 5_000, "{}", count(&html));
        // Another tag is compared with none of them.
        assert!(!read(&(bold(100) + &"<p>some text here</p>".repeat(10_000)), 0).1);
    }

    #[test]
    fn attributes_are_compared_with_a_new_one() {
        // `<html>` takes those of each that comes.
        let more = |n: usize| (0..n).map(|i| format!("<html{}>", (0..100).map(|k| format!(" a{i}b{k}")).collect::<String>())).collect::<String>();
        assert!(read(&more(400), 0).1 && !read(&more(5), 0).1);
        // An attribute is compared with all before it in the tag, also where the tag has no end. The `<b` in a value would put a reading that
        // has lost its place back on it, so they come without one too.
        let attributes = |n: usize| (0..n).map(|i| format!(" a{i}='> <b c'")).collect::<String>();
        for (start, end) in [("<p", ">x"), ("<p/", ""), ("x</p", ">x"), ("<!-- a --><p b=c", ">x"), ("<!-- a -> b --!><p", ">x"), ("<!--><p", ">x"), ("<!-x><p", ">x"), ("<!x-- ><p", ">x"), ("<?x><p", ">x"), ("1 <3 <<p", ">x"), ("<p>paddingpaddin</x ='><p", ">x"), ("<!doctype html>\n<p>padding<i x=\"<b a='\"><p", ">x"), ("<p>padding padding <i x=\"<!--\"><p", ">x"), ("<p>paddingpaddinpaddingpaddingpa<p", ">x"), ("<frameset>paddin<<p", ">x")] {
            let read = |n: usize| read(&format!("{start}{}{end}<q>", attributes(n)), 0).1;
            assert!(read(20_000) && !read(500), "{start}");
            let plain = |n: usize| self::read(&format!("{start}{}{end}<q>", " a".repeat(n)), 0).1;
            assert!(plain(20_000) && !plain(100), "{start} with plain ones");
        }
        // The next tag begins at none again, also where the parser says nothing of the last.
        assert!(!read(&"</x a b c>".repeat(5_000), 0).1);
        // A `/` ends the name of a tag or of an attribute, and what comes after it is a name, also a `=`.
        for (start, between) in [("<p", "/abc"), ("<p ", "=abc/"), ("<p", "/=abc"), ("<p", " a = b"), ("<p", " a='b'c"), ("<p", " a=b/c d")] {
            let count = |n: usize| {
                let mut reading = Attributes::default();
                reading.read(&format!("{start}{}", between.repeat(n)));
                reading.count
            };
            assert!((1_000..=2_000).contains(&count(1_000)), "{start}{between}: {}", count(1_000));
        }
        // Two readings can begin in the first 16 bytes. For the right one the `"` in the middle is no end of a value, for the other it is, and
        // from there both are at the same place: the count of the right one has to stay.
        let page = format!("<br><p x=\"<b y=\"{}\"{}>x<q>", " a".repeat(240), " a".repeat(240));
        assert!(page.starts_with("<br><p x=\"<b y=\" a") && read(&page, 0).1);
        // Words that are no attributes cost nothing.
        let words = "a<b c d ".repeat(50_000);
        for text in [format!("<!--!><p {words}-->"), format!("<!-- a --!-><p {words}-->"), format!("<!-- a -> {words}-->"), format!("<!-- {words}-->"), format!("<script>{words}</script>"), format!("<p a='{words}'>"), format!("<style>{words}</style>"), words.clone()] {
            assert_eq!(read(&(text.clone() + "<q>"), 0).1, text == words, "{}", &text[..10]);
        }
    }
}
