//! What a page may ask for with `var()` is bounded, for the whole page, and an honest page does not notice it, but for a long image that
//! very many elements take from a property (impeccable#28, #35). What is counted is the text that the styles hold and what was refused, not the time.

use impeccable_common::Io;
use impeccable_core::checks::css_scan::{scan_css_text_for_glow, scan_css_text_for_radial_halo};
use impeccable_core::checks::measures::refusals;
use impeccable_detect::cli::run_detect;
use impeccable_detect::engines::Engines;
use impeccable_html::cascade::build_static_style_map;
use impeccable_html::dom::StaticDocument;
use impeccable_html::{detect_html_source, DetectHtmlOptions, StaticHtmlEngine};

/// The page with its styles, and how many values were refused.
fn styled(css: &str, body: &str) -> (StaticDocument, usize) {
    let (mut doc, before) = (StaticDocument::parse(body), refusals());
    build_static_style_map(&mut doc, css, None, "x.html");
    (doc, refusals() - before)
}

/// The text of all styles: of the elements, of their hover state and of their placeholder.
fn held(doc: &StaticDocument) -> usize {
    let all = doc.all_elements();
    let styles = all.iter().flat_map(|e| [Some(e.style()), doc.get_hover_style(e.id()), doc.get_placeholder_style(e.id())]);
    styles.flatten().flat_map(|style| style.values()).map(String::len).sum()
}

fn value(doc: &StaticDocument, selector: &str, prop: &str) -> String {
    doc.query_selector_all(selector)[0].style()[prop].clone()
}

/// `--a0` is `first`, and each next one names the one before it `wide` times.
fn chain(first: &str, wide: usize, deep: usize) -> String {
    let lines = (1..=deep).map(|i| format!("--a{i}:{};", format!("var(--a{}) ", i - 1).repeat(wide)));
    format!(":root{{--a0:{first};{}}}", lines.collect::<String>())
}

const MIB: usize = 1 << 20;

#[test]
fn a_page_cannot_ask_for_any_amount_of_text() {
    let p = |n: usize| format!("<html><body>{}</body></html>", "<p>x</p>".repeat(n));
    let uses = |a: usize| format!("p{{background-image:var(--a{a});border-color:var(--a{a});outline-color:var(--a{a})}}");
    let long = "x".repeat(16_000);
    let color = format!("body{{color:{long}}}");
    for (name, css, body) in [
        ("doubled 40 times", chain("X X", 2, 40) + &uses(40), p(400)),
        ("20 wide, 8 deep", chain("X", 20, 8) + &uses(8), p(400)),
        ("420 bytes, on each element", chain("X X", 2, 12) + &uses(12), p(4_000)),
        ("one long value with 50,000 names", (0..50_000).fold(format!(":root{{--a0:{long};"), |s, i| s + &format!("--b{i}:var(--a0);")) + "}", p(1)),
        ("a long value that is inherited", format!("body{{font-family:{}}}", "x".repeat(60_000)), p(4_000)),
        (
            "short ones, by many elements",
            ["font-family", "font-style", "font-variant", "text-transform", "text-align"].map(|name| format!("body{{{name}:{}}}", "x".repeat(400))).concat(),
            p(9_000),
        ),
        ("by its keyword", format!("body{{background-image:{long}}} p{{background-image:inherit}}"), p(4_000)),
        ("a long color, beside another one of the hover state", color.clone() + "p:hover{background-color:red}", p(4_000)),
        ("by its keyword, in a hover rule", color.clone() + "p{color:red} p:hover{color:inherit}", p(4_000)),
        ("by its keyword, in a placeholder", color + "input::placeholder{color:inherit}", format!("<html><body>{}", "<input>".repeat(4_000))),
    ] {
        let (doc, refused) = styled(&css, &body);
        // The budget, and what the default style of so many elements holds.
        let most = 17 * MIB + doc.all_elements().len() * 500;
        assert!(held(&doc) < most, "{name}: {} bytes", held(&doc));
        assert!(refused > 0, "{name}");
    }
}

#[test]
fn a_step_to_an_ancestor_is_paid_for() {
    // Each level has a property, so a name that nobody declares is looked for in each. A long name costs more at each step.
    let css = format!("*{{--y:0}} b{{color:var(--{})}}", "n".repeat(6_400));
    let (doc, refused) = styled(&css, &format!("<html><body>{}{}", "<div>".repeat(500), "<b>x</b>".repeat(600)));
    assert!(refused > 0);
    assert_eq!(doc.query_selector_all("b").len(), 600);
    let (_, refused) = styled("*{--y:0} b{color:var(--n)}", &format!("<html><body>{}{}", "<div>".repeat(500), "<b>x</b>".repeat(600)));
    assert_eq!(refused, 0);
}

#[test]
fn a_value_that_reads_too_much_is_invalid() {
    let css = chain(&"x".repeat(100_000), 3, 1)
        + "body{color:rgb(1, 2, 3)} p{color:rgb(9, 9, 9)} p.a{color:var(--a1);background-color:var(--a1, rgb(4, 5, 6))}
           p.b{outline-color:var(--c)} div{--a1:rgb(7, 8, 9)} div p{color:var(--a1)} :root{--c:var(--a1)}";
    let (doc, refused) = styled(&css, "<html><body><p class=a>x</p><p class=b>x</p><div><p>y</p></div></body></html>");
    // Not the text of the declaration, nor a weaker one, but the inherited value or the initial one. So it is in CSS.
    assert_eq!(value(&doc, "p.a", "color"), "rgb(1, 2, 3)");
    assert_eq!(value(&doc, "p.a", "backgroundColor"), "rgb(4, 5, 6)");
    // A property whose own value was refused gives nothing either.
    assert_eq!(value(&doc, "p.b", "outlineColor"), "rgb(0, 0, 0)");
    // One that is declared nearer to the element is not touched by it.
    assert_eq!(value(&doc, "div p", "color"), "rgb(7, 8, 9)");
    assert!(refused > 0);
}

#[test]
fn a_chain_does_not_grow_a_value_past_the_limit() {
    // Each of the last ones adds 80 KB to the one before it. None of that is in the page as it is.
    let twice = |i: usize| format!("--a{}:var(--a{i})var(--a{i});", i + 1);
    let more = |i: usize| format!("--b{}:var(--b{i})var(--a13);", i + 1);
    let css = format!(":root{{--a0:0123456789;{}--b0:1;{}}}", (0..13).map(twice).collect::<String>(), (0..10).map(more).collect::<String>());
    let (doc, _) = styled(&(css.clone() + "p{background-image:var(--b1)}"), "<html><body><p>x</p></body></html>");
    assert_eq!(value(&doc, "p", "backgroundImage").len(), 81_921);
    let (doc, refused) = styled(&(css + "p{background-image:var(--b10)}"), "<html><body><p>x</p></body></html>");
    assert_eq!(value(&doc, "p", "backgroundImage"), "none");
    assert!(refused > 0);
}

#[test]
fn an_honest_page_is_read_whole() {
    let image = |bytes: usize| format!("url(data:image/png;base64,{})", "A".repeat(bytes));
    let (icon, photo) = (image(30_000), image(400_000));
    let icons = |n: usize| "<i></i>".repeat(n);
    // The text of a declaration is there for each element in any case, so it is not counted, with a `var()` beside it or without.
    for (css, body) in [
        (format!("i{{background-image:{icon}}}"), icons(2_000)),
        (format!(":root{{--c:red}} i{{background-image:linear-gradient(var(--c),blue),{icon}}}"), icons(2_000)),
        (format!("i{{background-image:var(--no, {icon})}}"), icons(2_000)),
        (format!(":root{{--i:{icon}}} i{{background-image:var(--i)}}"), icons(500)),
        // An image that a page has once, as SingleFile saves it, and by way of a second property.
        (format!(":root{{--c:red;--i:{photo};--j:linear-gradient(var(--c),blue),var(--i)}} i{{background-image:var(--c),var(--j)}}"), icons(3)),
        (format!(":root{{--c:red;--i:{photo}}} i{{background-image:linear-gradient(var(--c),blue),var(--i)}}"), icons(3)),
    ] {
        let (doc, refused) = styled(&css, &body);
        assert_eq!(refused, 0, "{}", &css[..60]);
        assert!(doc.query_selector_all("i").iter().all(|e| e.style()["backgroundImage"].len() > 30_000), "{}", &css[..60]);
    }

    // Utility classes, with a few properties on every element, as Tailwind 3 has them.
    let css = ":root{--s:.25rem} *{--o:1;--r:0 0 #0000;--w:0 0 #0000} .b{--o:.5;background-color:rgb(1 2 3/var(--o,1));padding:calc(var(--s)*4)}
               .w{--w:0 0 8px red;box-shadow:var(--r,0 0 #0000),var(--w)} .t{color:rgb(17 24 39/var(--o,1))}";
    let (doc, refused) = styled(css, &"<div class='b w t'><p class='b t'><a class='b w t'>x</a></p></div>".repeat(3_000));
    assert_eq!(refused, 0);
    let last = doc.query_selector_all("a").last().copied().expect("an element");
    assert_eq!(last.style()["boxShadow"], "0 0 #0000,0 0 8px red");
}

#[test]
fn custom_properties_come_from_the_nearest_ancestor() {
    let css = "html{--a:1px;--b:var(--a);--c:var(--late, 5px);--late:6px} section{--a:2px} b{--a:3px;--d:var(--a)}
               p{border-radius:var(--a);width:var(--b);height:var(--c);letter-spacing:var(--late)} b p{width:var(--d)}";
    let html = "<html><body><p id=x></p><section><div><p id=y></p></div><b><p id=z></p></b></section><p id=w></p></body></html>";
    let (doc, _) = styled(css, html);
    for (id, want) in [("#x", ["1px", "1px"]), ("#y", ["2px", "1px"]), ("#z", ["3px", "3px"]), ("#w", ["1px", "1px"])] {
        assert_eq!([value(&doc, id, "borderRadius"), value(&doc, id, "width")], want, "{id}");
        assert_eq!([value(&doc, id, "height"), value(&doc, id, "letterSpacing")], ["5px", "6px"], "{id}");
    }
}

#[test]
fn the_scan_of_a_stylesheet_is_bounded() {
    let hits = |css: String| {
        let before = refusals();
        (scan_css_text_for_glow(&(css + "body{background:#000}")).len(), refusals() - before)
    };
    assert_eq!(hits(".g{box-shadow:0 0 24px var(--c)}:root{--c:#0ff}".into()), (1, 0));
    assert_eq!(hits(chain("#0ff", 1, 7) + ".g{box-shadow:0 0 24px var(--a7)}"), (1, 0));
    // 60 KB that 2,000 rules use: one budget is for all of them.
    let rules = (0..2_000).map(|i| format!(".c{i}{{box-shadow:0 0 8px var(--v)}}")).collect::<String>();
    assert!(hits(format!(":root{{--v:{}}}{rules}", "var(--nope) ".repeat(5_000))).1 > 1_000);
    // Gradients inside of each other: what is read of each is paid for, and those of an honest sheet are all read.
    let halo = |deep: usize| {
        let before = refusals();
        scan_css_text_for_radial_halo(&format!("body{{background:#000}}.g{{background:{}{}}}", "radial-gradient(".repeat(deep), ")".repeat(deep)));
        refusals() - before
    };
    assert_eq!((halo(20), halo(2_000)), (0, 1));
}

#[test]
fn a_long_value_is_checked_in_one_pass() {
    // Some 100 KB from a few hundred bytes, on each of 10 elements. By the square of its length each takes many seconds.
    for (first, uses) in [(",".repeat(8), "p{box-shadow:var(--a14)}"), ("#000 rgb(0)".into(), "p{background-image:linear-gradient(var(--a13))}")] {
        let twice = |i: usize| format!(":root{{--a{}:var(--a{i})var(--a{i})}}", i + 1);
        let css = chain(&first, 1, 0) + &(0..14).map(twice).collect::<String>() + uses;
        let page = format!("<!doctype html><html><head><style>{css}</style></head><body>{}</body></html>", "<p>x</p>".repeat(10));
        let (doc, _) = styled(&css, "<html><body><p>x</p></body></html>");
        assert!(held(&doc) > 40_000, "{uses}: {}", held(&doc));
        detect_html_source(&page, std::path::Path::new("/nonexistent/x.html"), &DetectHtmlOptions::default());
    }
}

/// What `impeccable detect` says on stderr for a file with this name and text.
fn stderr_of(name: &str, text: &str) -> String {
    let dir = std::env::temp_dir().join(format!("impeccable-var-budget-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), text).unwrap();
    let (mut io, out) = Io::captured("", dir.clone(), Default::default());
    let engines = Engines { html: &StaticHtmlEngine { static_rule_pack: None }, url: None };
    run_detect(&[dir.join(name).to_string_lossy().into_owned()], &mut io, &engines);
    std::fs::remove_dir_all(&dir).unwrap();
    let err = String::from_utf8(out.stderr.borrow().clone()).unwrap();
    err
}

#[test]
fn the_user_hears_of_it() {
    // No element has one of the classes, so in the page it is a scan of the text alone that runs out.
    let long = format!(":root{{--l:{}}}body{{background:#000}}", "x".repeat(100_000));
    // The glow is looked for in a page, the stripe in a stylesheet too.
    let rule = |i: usize| format!(".c{i}{{box-shadow:0 0 24px var(--l)}}.c{i}::before{{content:'';position:absolute;left:0;top:0;bottom:0;width:4px;background:var(--l)}}");
    let css = long + &(0..60).map(rule).collect::<String>();
    let page = |css: &str| format!("<!doctype html><html><head><style>{css}</style></head><body><p>x</p></body></html>");
    let told = |err: &str, name: &str| err.lines().filter(|l| l.contains("some were skipped") && l.contains(name)).count();
    for (name, text, honest) in [("a.html", page(&css), page(":root{--c:red}p{color:var(--c)}")), ("a.css", css.clone(), ":root{--c:red}p{color:var(--c)}".to_string())] {
        let err = stderr_of(name, &text);
        assert_eq!(told(&err, name), 1, "{name}: {err}");
        assert_eq!(told(&stderr_of(name, &honest), name), 0, "{name}");
    }
}
