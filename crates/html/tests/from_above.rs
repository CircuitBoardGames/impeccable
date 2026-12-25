//! What an element gets from its ancestors is worked out once for each element (impeccable#58, impeccable#143): the answers are those of
//! a walk to the top, in whatever order the elements ask, and a page nested thousands deep does not take the square of its depth.

use ego_tree::NodeId;
use impeccable_core::color::Rgba;
use impeccable_html::background::{colored_ancestor, faded_from, resolve_background_info, resolve_font_size_px, resolve_gradient_stops};
use impeccable_html::cascade::make_default_style;
use impeccable_html::dom::{StaticDocument, StaticElement};
use impeccable_html::page::check_page_layout;
use std::time::{Duration, Instant};

/// `<body>` and the elements in it by their `id`, each with the styles that are given for it.
fn page(html: &str, styles: &[(&str, &[(&str, &str)])]) -> StaticDocument {
    styled(StaticDocument::parse(&source(html)), styles)
}

fn source(html: &str) -> String {
    format!("<!doctype html><html><body id=body>{html}</body></html>")
}

fn styled(mut doc: StaticDocument, styles: &[(&str, &[(&str, &str)])]) -> StaticDocument {
    for (id, own) in styles {
        let node = at(&doc, id).id();
        restyle(&mut doc, node, own);
    }
    doc
}

fn restyle(doc: &mut StaticDocument, node: NodeId, own: &[(&str, &str)]) {
    let mut style = make_default_style();
    style.extend(own.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    doc.set_style(node, style);
}

fn at<'a>(doc: &'a StaticDocument, id: &str) -> StaticElement<'a> {
    doc.query_selector(&format!("#{id}")).unwrap()
}

fn rgb(c: &Rgba) -> [f64; 3] {
    [c.r, c.g, c.b]
}

fn id_of(el: Option<StaticElement<'_>>) -> Option<String> {
    el.map(|el| el.id_attr().to_string())
}

const RED: (&str, &str) = ("backgroundColor", "rgba(255, 0, 0, 0.5)");
const BLUE: (&str, &str) = ("backgroundColor", "rgba(0, 0, 255, 0.5)");

#[test]
fn colors_lie_over_each_other_from_the_top_down() {
    let doc = page("<div id=a><div id=b><p id=c>x</p></div></div>", &[("body", &[("backgroundColor", "rgb(0, 0, 0)")]), ("a", &[RED]), ("b", &[BLUE])]);
    for id in ["c", "b"] {
        assert_eq!(resolve_background_info(&at(&doc, id), None).color.as_ref().map(rgb), Some([64.0, 0.0, 128.0]), "{id}");
    }
    assert_eq!(resolve_background_info(&at(&doc, "a"), None).color.as_ref().map(rgb), Some([128.0, 0.0, 0.0]));
}

#[test]
fn a_gradient_comes_from_the_nearest_element_with_the_colors_over_it() {
    let black_white = ("backgroundImage", "linear-gradient(#000000, #ffffff)");
    let green = ("backgroundImage", "linear-gradient(#00ff00, #00ff00)");
    let doc = page(
        "<div id=a><div id=b><p id=c>x</p></div></div><div id=d><p id=e>x</p></div><div id=f><p id=g>x</p></div>",
        &[("body", &[black_white]), ("a", &[RED]), ("b", &[BLUE]), ("d", &[green]), ("f", &[("backgroundColor", "rgb(9, 9, 9)")])],
    );
    let stops = |id: &str| resolve_gradient_stops(&at(&doc, id), None).map(|stops| stops.iter().map(rgb).collect::<Vec<_>>());
    assert_eq!(stops("c"), Some(vec![[64.0, 0.0, 128.0], [128.0, 64.0, 192.0]]));
    assert_eq!(stops("a"), Some(vec![[128.0, 0.0, 0.0], [255.0, 128.0, 128.0]]));
    assert_eq!(stops("body"), Some(vec![[0.0; 3], [255.0; 3]]));
    assert_eq!(stops("e"), Some(vec![[0.0, 255.0, 0.0]; 2]));
    assert_eq!(stops("g"), None, "an opaque color hides the gradient");
}

#[test]
fn a_new_style_is_seen_by_the_elements_below() {
    let mut doc = page("<div id=a><p id=b>x</p></div>", &[("a", &[("fontSize", "20px")]), ("b", &[("fontSize", "inherit")])]);
    let all = |doc: &StaticDocument| {
        let b = at(doc, "b");
        let color = resolve_background_info(&b, None).color.as_ref().map(rgb);
        let stops = resolve_gradient_stops(&b, None).map(|s| s.len());
        (color, stops, resolve_font_size_px(&b).unwrap(), id_of(colored_ancestor(&b)), id_of(faded_from(&b)))
    };
    assert_eq!(all(&doc), (Some([255.0; 3]), None, 20.0, None, None));
    let a = at(&doc, "a").id();
    restyle(&mut doc, a, &[("fontSize", "30px"), ("backgroundColor", "rgb(1, 2, 3)"), ("opacity", "0.5")]);
    assert_eq!(all(&doc), (Some([1.0, 2.0, 3.0]), None, 30.0, Some("a".into()), Some("a".into())));
    restyle(&mut doc, a, &[("backgroundImage", "linear-gradient(#000000, #ffffff)")]);
    assert_eq!(all(&doc), (None, Some(2), 16.0, None, None));
}

#[test]
fn sizes_opacity_and_colors_are_those_of_the_nearest_element_that_has_one() {
    let doc = page(
        "<div id=a><div id=b><div id=c><p id=d>x</p></div></div></div><p id=e>x</p>",
        &[
            ("a", &[("fontSize", "20px"), ("opacity", "0.5"), ("backgroundColor", "red")]),
            ("b", &[("fontSize", "150%")]),
            ("c", &[("fontSize", "0.5em"), ("opacity", "0.9"), ("backgroundColor", "blue")]),
            ("d", &[("fontSize", "inherit"), ("opacity", "1.0"), ("backgroundColor", "green")]),
        ],
    );
    let sizes: Vec<f64> = ["d", "c", "b", "a", "e"].iter().map(|id| resolve_font_size_px(&at(&doc, id)).unwrap()).collect();
    assert_eq!(sizes, [15.0, 15.0, 30.0, 20.0, 16.0]);
    let faded: Vec<_> = ["d", "c", "b", "a", "e"].iter().map(|id| id_of(faded_from(&at(&doc, id)))).collect();
    assert_eq!(faded, [Some("c".into()), Some("c".into()), Some("a".into()), Some("a".into()), None]);
    let colored: Vec<_> = ["d", "c", "b", "a", "e"].iter().map(|id| id_of(colored_ancestor(&at(&doc, id)))).collect();
    assert_eq!(colored, [Some("c".into()), Some("a".into()), Some("a".into()), None, None]);
}

#[test]
fn closest_is_the_nearest_match_for_each_selector() {
    let doc = page("<div id=a class=x><section id=b><div id=c class=x><p id=d>x</p></div><p id=e>x</p></section></div>", &[]);
    for _ in 0..2 {
        let found: Vec<_> = ["d", "e", "c", "b", "a", "body"].iter().map(|id| id_of(at(&doc, id).closest(".x"))).collect();
        assert_eq!(found, [Some("c".into()), Some("a".into()), Some("c".into()), Some("a".into()), Some("a".into()), None]);
        assert_eq!(id_of(at(&doc, "d").closest("section")), Some("b".into()));
        assert_eq!(id_of(at(&doc, "a").closest("section")), None);
        assert_eq!(id_of(at(&doc, "d").closest("p:focus")), None);
    }
}

#[test]
fn only_the_innermost_card_in_a_card_is_reported() {
    let cards = |html: &str| -> Vec<String> { check_page_layout(&page(html, &[])).into_iter().map(|hit| hit.snippet).collect() };
    let card = |tag: &str, inner: &str| format!("<{tag} class='shadow rounded-lg bg-white'>{inner}</{tag}>");
    let text = "text that is long enough";
    assert_eq!(cards(&card("div", text)), [""; 0]);
    assert_eq!(cards(&card("div", &card("section", text))), ["Card inside card (section)"]);
    assert_eq!(cards(&card("div", &format!("<div><p>{}</p></div>", card("section", text)))), ["Card inside card (section)"], "not a direct child");
    assert_eq!(cards(&card("div", &card("section", &format!("<div>{}</div>", card("article", text))))), ["Card inside card (article)"]);
    assert_eq!(cards(&card("div", &(card("section", text) + &card("article", text)))), ["Card inside card (section) (and 1 more)"], "one for the panel");
    assert_eq!(cards(&(card("div", text) + &card("section", text))), [""; 0], "side by side");
}

/// Each card reads all that is in it, to see whether that is a figure with its caption. Past a number of elements it no longer does.
#[test]
fn cards_around_a_large_figure_are_not_all_read() {
    let cards = |depth: usize| {
        let html = format!("{}<svg>{}</svg><figcaption>A caption of a figure</figcaption>", "<div class='shadow rounded-lg bg-white'>".repeat(depth), "<path/>".repeat(10_000));
        check_page_layout(&page(&html, &[])).len()
    };
    assert_eq!((cards(3), cards(100)), (0, 1));
}

/// The time that `ask` takes for all elements of a page of `tag`s nested `depth` deep.
fn time(depth: usize, tag: &str, class: &str, ask: impl Fn(&StaticDocument, &[StaticElement<'_>])) -> Duration {
    let html = format!("<{tag} class='{class}'>").repeat(depth) + "text that is long enough";
    // Not by `parse`, which limits the depth: then a walk to the top for each element is not slow enough to be seen.
    let doc = StaticDocument::new(scraper::Html::parse_document(&source(&html)));
    let doc = styled(doc, &[("body", &[("backgroundImage", "linear-gradient(#000000, #ffffff)")])]);
    let mut all = doc.query_selector_all("*");
    // The deepest one first, as that is the longest walk, then the others from the top.
    all.rotate_right(1);
    assert!(all.len() > depth);
    let start = Instant::now();
    ask(&doc, &all);
    start.elapsed()
}

/// Each of these took the square of the depth. The elements are `<span>`s, as the parser itself takes the square of it for `<div>`s.
/// The limit is far from both: with the lookups each takes a fraction of a second in a debug build.
#[test]
fn a_deep_page_does_not_take_the_square_of_its_depth() {
    const DEPTH: usize = 5_000;
    const LIMIT: Duration = Duration::from_secs(5);
    let each = |ask: fn(&StaticElement<'_>)| time(DEPTH, "span", "", |_, all| all.iter().for_each(ask));
    let times = [
        ("background", each(|el| assert!(!resolve_background_info(el, None).unresolved))),
        ("gradient", each(|el| assert_eq!(resolve_gradient_stops(el, None).is_some(), !matches!(el.tag_lower().as_str(), "html" | "head")))),
        ("font size", each(|el| assert_eq!(resolve_font_size_px(el), Some(16.0)))),
        ("color above", each(|el| assert!(colored_ancestor(el).is_none()))),
        ("opacity", each(|el| assert!(faded_from(el).is_none()))),
        ("closest", each(|el| assert!(el.closest(".none").is_none()))),
        ("cards", time(DEPTH / 4, "div", "shadow rounded-lg bg-white", |doc, _| assert_eq!(check_page_layout(doc).len(), 1))),
    ];
    println!("{times:?}");
    let slow: Vec<_> = times.iter().filter(|(_, time)| *time > LIMIT).collect();
    assert!(slow.is_empty(), "{slow:?} of {times:?}");
}
