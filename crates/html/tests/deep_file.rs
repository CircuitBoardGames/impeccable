//! What recurses once for each level of a file must not end the process when the file is nested deep: `:has` in the page's own CSS
//! (impeccable#153), and brackets in the CSS (impeccable#156). Below them, files that kept the scan busy.

use impeccable_core::checks::rules::split_more_count;
use impeccable_html::{detect_html_source, DetectHtmlOptions};
use std::path::Path;
use std::process::Command;

/// What a test in the child prints at its end. A pass alone does not say that it ran.
const SCANNED: &str = "scanned in the child process";

/// A stack that overflows ends its process, so the scan is in a child. Its stack is of a fixed size: without the limit for the depth it
/// overflows in a release build too, whatever `RUST_MIN_STACK` is here.
fn passes_in_a_child(test: &str) {
    let out = Command::new(std::env::current_exe().expect("the test binary"))
        .args([test, "--exact", "--ignored", "--nocapture"])
        .env("RUST_MIN_STACK", (1024 * 1024).to_string())
        .output()
        .expect("run the test binary");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && stdout.contains(SCANNED), "{}\n{stdout}{}", out.status, String::from_utf8_lossy(&out.stderr));
}

/// How many times a page breaks a rule: findings that read the same are one, with `(and 2 more)` behind it.
fn times(rule: &str, found: &[impeccable_core::findings::Finding]) -> usize {
    found.iter().filter(|finding| finding.antipattern == rule).map(|finding| 1 + split_more_count(&finding.snippet).1).sum()
}

/// The rules that a page with this CSS breaks. Its one text has a low contrast.
fn scan(css: &str, link: &str, spans: usize, dir: &Path) -> (Vec<String>, usize) {
    let open = "<span>".repeat(spans);
    let html = format!(
        "<!doctype html><html><head><style>{css}</style>{link}</head><body>{open}\
         <p style='color:#777777;background-color:#888888'>some text that is long enough</p></body></html>"
    );
    let warnings = std::cell::Cell::new(0);
    let warn = |_: &str| warnings.set(warnings.get() + 1);
    let options = DetectHtmlOptions { warn: Some(&warn), ..Default::default() };
    let found = detect_html_source(&html, &dir.join("x.html"), &options);
    (found.into_iter().flat_map(|finding| vec![finding.antipattern; 1 + split_more_count(&finding.snippet).1]).collect(), warnings.get())
}

#[test]
fn a_deep_file_with_has_in_its_css_is_scanned() {
    passes_in_a_child("deep_html");
}

#[test]
#[ignore = "run by a_deep_file_with_has_in_its_css_is_scanned"]
fn deep_html() {
    let scan = |depth: usize| scan("span:has(p){color:red}", "", depth, Path::new("/nonexistent")).0;
    let shallow = scan(3);
    assert!(shallow.contains(&"low-contrast".to_string()), "{shallow:?}");
    assert_eq!(scan(10_000), shallow, "what is too deep is still looked at");
    println!("{SCANNED}");
}

#[test]
fn a_file_with_deep_css_is_scanned() {
    passes_in_a_child("deep_css");
}

#[test]
#[ignore = "run by a_file_with_deep_css_is_scanned"]
fn deep_css() {
    // The first is just not too deep: it is read, and has to fit on this stack.
    const DEPTHS: [(usize, usize); 2] = [(64, 0), (50_000, 1)];
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("deep-css-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (plain, _) = scan("", "", 1, &dir);
    assert!(plain.contains(&"low-contrast".to_string()), "{plain:?}");
    let shapes: [fn(usize) -> String; 6] = [
        |n| format!("{}p{}{{margin:0}}", ":is(".repeat(n), ")".repeat(n)),
        |n| format!("{}p{}{{margin:0}}", ":not(".repeat(n), ")".repeat(n)),
        |n| format!("{}p{{margin:0}}{}", "@media screen{".repeat(n - 1), "}".repeat(n - 1)),
        |n| format!("p{{margin:{}0{}}}", "(".repeat(n - 1), ")".repeat(n - 1)),
        |n| format!("p{{margin:{}0{}}}", "calc(".repeat(n - 1), ")".repeat(n - 1)),
        |n| format!("p{}", "{margin:".repeat(n)),
    ];
    // A long row of combinators, with as many elements to match. Only the last element is a `.z`, so it is tried once.
    let row = |steps: usize, element: &str| {
        let selector = format!("i{}+i.z", "+i".repeat(steps - 1));
        scan(&format!("{selector}{{margin:0}}"), &format!("</head>{}<i class=z></i>", element.repeat(steps)), 1, &dir)
    };
    for steps in [128, 5_000] {
        assert_eq!(row(steps, "<i></i>"), (plain.clone(), 0), "{steps} steps");
    }
    // Selectors that are nested deep, though the style sheet is not: an escaped quote misleads the split of the list, and a scanner of the
    // text takes a string, or a `style` attribute, for a rule. Escaped, `:is` is not taken out before the parse.
    let deep = |is: &str| format!("{}p{}", is.repeat(50_000), ")".repeat(50_000));
    let rule = format!("}}{}{{background:repeating-linear-gradient(red,red 1px)", deep(":\\69s("));
    let split = format!(".a\\\"[b=\",{}\"]{{color:red}}", deep(":is("));
    assert_eq!(scan(&split, "", 1, &dir), (plain.clone(), 0));
    for (css, link) in [(format!("a{{content:\"{rule}}}\"}}"), String::new()), (String::new(), format!("</head><body><p style='{rule}'>"))] {
        let (found, _) = scan(&css, &link, 1, &dir);
        assert!(found.contains(&"repeating-stripes-gradient".to_string()), "the scanner has seen the rule: {found:?}");
    }
    // css-tree and cssparser do not end these `url(` at the same place: for the first, all that follows is in it, or in a string.
    for css in [
        format!(":contains(url(a \\)):is({}){{margin:0}}", deep(":is(")),
        format!(":contains(u\\72l(a'b)):is({}')){{margin:0}}", deep(":is(")),
        format!("{}p{}{{margin:0}}", ":is(:contains(\0url(()))".repeat(50_000), ")".repeat(50_000)),
    ] {
        std::fs::write(dir.join("x.css"), &css).unwrap();
        for (css, link) in [(css.as_str(), ""), ("", "<link rel=stylesheet href=x.css>")] {
            assert_eq!(scan(css, link, 1, &dir).0, plain, "{:?}", &css[..css.len().min(30)]);
        }
    }
    // All limits at once, and it matches: 62 `:is` with two steps each, and in them a `:has` that goes down 500 levels.
    let chain = format!("{}b:has(u){}", ":is(".repeat(62), ")+i+i".repeat(62));
    let body = format!("</head><body><b>{}<u></u>{}</b>{}<i>some other text of enough length</i>", "<span>".repeat(500), "</span>".repeat(500), "<i></i>".repeat(123));
    let low = |css: &str| scan(css, &body, 1, &dir).0.iter().filter(|rule| *rule == "low-contrast").count();
    assert_eq!((low(""), low(&format!("{chain}{{color:#777777;background-color:#888888}}"))), (1, 2));
    for (depth, warnings) in DEPTHS {
        for shape in shapes {
            let css = shape(depth);
            let start = &css[..30];
            assert_eq!(scan(&css, "", 1, &dir), (plain.clone(), warnings), "{depth} in the page: {start}");
            std::fs::write(dir.join("x.css"), &css).unwrap();
            assert_eq!(scan("", "<link rel=stylesheet href=x.css>", 1, &dir), (plain.clone(), warnings), "{depth} linked: {start}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
    println!("{SCANNED}");
}

/// impeccable#155: the parser takes the square of the depth for `<div>`. The time that it may take is a budget, so this is not in a child.
#[test]
fn a_file_of_nested_div_is_read_as_far_as_the_budget_goes() {
    let warnings = std::cell::RefCell::new(Vec::new());
    let warn = |m: &str| warnings.borrow_mut().push(m.to_string());
    let options = DetectHtmlOptions { warn: Some(&warn), ..Default::default() };
    let html = format!("<!doctype html><html><body><p style='color:#777777;background-color:#888888'>some text that is long enough</p>{}", "<div>".repeat(200_000));
    let found = detect_html_source(&html, Path::new("/nonexistent/x.html"), &options);
    assert!(found.iter().any(|finding| finding.antipattern == "low-contrast"), "the start is checked");
    let warnings = warnings.into_inner();
    assert!(warnings.len() == 1 && warnings[0].contains("only the start of the file was parsed"), "{warnings:?}");
}

/// impeccable#159: 350 bytes kept the scan busy for ever. The rules of that selector are lost, with a message, and no others.
#[test]
fn a_selector_that_takes_too_long_to_match_is_skipped() {
    let warnings = std::cell::RefCell::new(Vec::new());
    let warn = |m: &str| warnings.borrow_mut().push(m.to_string());
    let options = DetectHtmlOptions { warn: Some(&warn), ..Default::default() };
    let slow = format!("{}q i{} b", ":is(".repeat(60), ") i".repeat(60));
    // The last one asks for some more than its free steps, so it needs what the slow one may not take.
    let html = format!(
        "<!doctype html><html><head><style>{slow}{{color:red}} {slow}{{margin:0}} :is(q i) i p,p{{color:#777777;background-color:#888888}}</style></head>\
         <body>{}<p>some text that is long enough</p><b></b></body></html>",
        "<i>".repeat(60)
    );
    let found = detect_html_source(&html, Path::new("/nonexistent/x.html"), &options);
    assert!(found.iter().any(|finding| finding.antipattern == "low-contrast"), "the other rules are matched");
    let warnings = warnings.into_inner();
    assert!(warnings.len() == 1 && warnings[0].contains(" 1 CSS selector(s) of "), "given up once, not again for each rule: {warnings:?}");
}

/// impeccable#159: a rule has a finding for each of its animations, and all of them ask what the one selector matches.
#[test]
fn a_selector_is_matched_once_for_all_animations_of_its_rule() {
    let warnings = std::cell::RefCell::new(Vec::new());
    let warn = |m: &str| warnings.borrow_mut().push(m.to_string());
    let options = DetectHtmlOptions { warn: Some(&warn), ..Default::default() };
    let names: Vec<_> = (0..200).map(|i| format!("m{i}")).collect();
    let frames: String = names.iter().map(|name| format!("@keyframes {name}{{to{{transform:translateX(-99%)}}}}")).collect();
    // One match takes some millions of steps, 200 of them more than there are. No pseudo-class: those are taken out before the page is asked.
    let html = format!(
        "<!doctype html><html><head><style>{frames}b~i{{animation-name:{};animation-iteration-count:infinite}}</style></head><body>{}</body></html>",
        names.join(","), "<i></i>".repeat(2_000)
    );
    let found = detect_html_source(&html, Path::new("/nonexistent/x.html"), &options);
    assert_eq!(found.iter().filter(|finding| finding.antipattern == "marquee").count(), 200);
    assert!(warnings.into_inner().is_empty());
}

/// impeccable#159: the same selector in many rules is matched once, so they all count, or none does. Here the last one makes it right.
#[test]
fn a_slow_selector_of_many_rules_counts_in_all_of_them() {
    let scan = |last: &str| {
        let warnings = std::cell::Cell::new(0);
        let warn = |_: &str| warnings.set(warnings.get() + 1);
        let options = DetectHtmlOptions { warn: Some(&warn), ..Default::default() };
        let html = format!(
            "<!doctype html><html><head><style>{}{last}</style></head><body><ul><li class=a></li>{}<li>some text that is long enough</li></ul></body></html>",
            ".a~li{color:#777777;background-color:#888888}".repeat(29), "<li></li>".repeat(3_000)
        );
        let found = detect_html_source(&html, Path::new("/nonexistent/x.html"), &options);
        (times("low-contrast", &found), warnings.get())
    };
    assert_eq!((scan(""), scan(".a~li{color:#000000;background-color:#ffffff}")), ((1, 0), (0, 0)));
}

/// impeccable#160: the selectors of a rule share its declarations, and what they set together is bounded. The rule after them still counts.
#[test]
fn a_long_list_with_many_declarations_is_read() {
    // That it takes no gigabytes is for `the_selectors_of_a_list_share_their_declarations`: with enough memory this passes without that too.
    const LOW: &str = "{color:#777777;background-color:#888888}";
    // How many texts have a low contrast, and the numbers of the warnings: rules and `style` attributes.
    let scan = |css: &str, body: &str| {
        let warnings = std::cell::RefCell::new(Vec::new());
        let warn = |m: &str| warnings.borrow_mut().push(m.to_string());
        let options = DetectHtmlOptions { warn: Some(&warn), ..Default::default() };
        let html = format!("<!doctype html><html><head><style>{css} p{LOW}</style></head><body>{body}<p>some text that is long enough</p></body></html>");
        let found = detect_html_source(&html, Path::new("/nonexistent/x.html"), &options);
        let numbers: Vec<usize> = warnings.into_inner().iter().flat_map(|m| m.split(' ')).filter_map(|word| word.parse().ok()).collect();
        (times("low-contrast", &found), numbers)
    };
    let list = |one: &str, n: usize| vec![one; n].join(",");
    let link = "<a>some other text of enough length</a>";
    assert_eq!(scan(&format!("{}{{{}}}", list("a", 5_000), "margin-top:1px;".repeat(5_000)), link), (1, vec![]));
    assert_eq!(scan(&format!("{}{{{}}}", list("a::before", 5_000), "margin-top:1px;".repeat(5_000)), link), (1, vec![]));
    // What a rule paints before an element is read once, not for each selector.
    assert_eq!(scan(&format!("{}{{position:absolute;inset:{}}}", list("a::before", 5_000), "0 ".repeat(20_000)), link), (1, vec![]));
    // One that does not fit is counted, and a small one for the same element is still read.
    let long = |elements: usize| scan(&format!("*{{--a:{}}} a{LOW}", "x".repeat(200_000)), &format!("{link}{}", "<i></i>".repeat(elements)));
    assert_eq!((long(3_000), long(50)), ((2, vec![1, 0]), (2, vec![])));
}

/// The findings of a page that took minutes, or the memory of the machine: some loop went over all of it again for each selector,
/// declaration, element or text (impeccable#165, impeccable#171). What it has to find is counted, so none is lost for the time.
fn in_time(css: &str, body: &str) -> Vec<impeccable_core::findings::Finding> {
    // A debug build on a slow machine takes up to a minute for one of these; the loops that this is about took more than two.
    timed_within(std::time::Duration::from_secs(120), css, body)
}

/// The findings of a page whose scan ends in this time. One that does not is not waited for: a loop can take an hour (the comments of
/// `many_declarations_of_a_rule_find_its_selector`), and a test that is stopped from outside says nothing.
fn timed_within(limit: std::time::Duration, css: &str, body: &str) -> Vec<impeccable_core::findings::Finding> {
    let (css, body, (done, scanned)) = (css.to_string(), body.to_string(), std::sync::mpsc::channel());
    std::thread::spawn(move || done.send(timed(&css, &body).0));
    scanned.recv_timeout(limit).unwrap_or_else(|e| panic!("no result in {limit:?}: {e}"))
}

/// The same for a loop that takes less than those minutes: a page as large that has no need of the loop is timed first, and the
/// page itself may take 2.5 times as long and a second. So a slow machine is slow for both.
fn in_time_beside(plain: (&str, &str), page: (&str, &str)) -> Vec<impeccable_core::findings::Finding> {
    let (_, plain) = timed(plain.0, plain.1);
    timed_within(plain.mul_f64(2.5) + std::time::Duration::from_secs(1), page.0, page.1)
}

fn timed(css: &str, body: &str) -> (Vec<impeccable_core::findings::Finding>, std::time::Duration) {
    let html = format!("<!doctype html><html><head><style>{css}</style></head><body>{body}</body></html>");
    let start = std::time::Instant::now();
    let found = detect_html_source(&html, Path::new("/nonexistent/x.html"), &DetectHtmlOptions::default());
    let took = start.elapsed();
    eprintln!("{took:?} for {} KB", html.len() / 1024);
    (found, took)
}

fn many(n: usize, one: impl Fn(usize) -> String) -> String {
    (0..n).map(one).collect()
}

fn dot(list: String) -> String {
    format!("@keyframes pulse{{50%{{opacity:.5}}}} {}{{width:8px;height:8px;border-radius:50%;animation:pulse 1s infinite}}", list.trim_end_matches(','))
}

#[test]
fn many_selectors_of_a_pulsing_dot_end_with_the_same_class() {
    let same = dot(many(1_000, |i| format!(".b{i} .a,")));
    for landmarks in ["<nav></nav>", ""] {
        let found = in_time(&same, &format!("{}{}", landmarks.repeat(3_000), "<p class=\"a\"></p>".repeat(3_000)));
        assert_eq!(times("pulsing-dot", &found), 1_000);
    }
}

#[test]
fn each_selector_of_a_pulsing_dot_is_looked_up_in_the_landmarks() {
    let body = "<header><i class=\"a7 a3\"></i></header><i class=\"a5\"></i>";
    let found = in_time(&dot(many(30_000, |i| format!(".a{i},"))), body);
    assert_eq!(times("pulsing-dot", &found), 30_000);
    let in_header: Vec<_> = found.iter().filter(|finding| finding.snippet.ends_with(" in header/nav")).map(|finding| &finding.snippet[..3]).collect();
    assert_eq!(in_header, [".a3", ".a7"]);
}

fn marquees(names: &[String]) -> String {
    names.iter().map(|name| format!("@keyframes {name}{{to{{transform:translateX(-99%)}}}}")).collect()
}

fn all_of(names: &[String]) -> String {
    format!("{{animation-name:{};animation-iteration-count:infinite}}", names.join(","))
}

#[test]
fn many_marquees_are_found_once_each() {
    let names: Vec<String> = ('a'..='z').chain('A'..='Z').map(String::from).collect();
    let rules = many(3_500, |i| format!(".r{}{}", i % 2_600, all_of(&names)));
    assert_eq!(times("marquee", &in_time(&(marquees(&names) + &rules), "")), 2_600 * names.len());
}

/// A long list of selectors was copied for each of the animations: gigabytes for 400 KB. What is left out is told.
#[test]
fn a_long_list_with_many_marquees_is_not_copied_for_each() {
    let warnings = std::cell::RefCell::new(Vec::new());
    let warn = |m: &str| warnings.borrow_mut().push(m.to_string());
    let options = DetectHtmlOptions { warn: Some(&warn), ..Default::default() };
    let names: Vec<String> = (0..3_000).map(|i| format!("m{i}")).collect();
    let long = |class: &str| format!("{}.last{}", many(15_000, |i| format!(".{class}{i},")), all_of(&names));
    let css = format!("{}{} {} .other{}", marquees(&names), long("s"), long("t"), all_of(&names[..2]));
    let html = format!("<!doctype html><html><head><style>{css}</style></head><body></body></html>");
    let found = detect_html_source(&html, Path::new("/nonexistent/x.html"), &options);
    let copied: usize = found.iter().map(|finding| finding.snippet.len()).sum();
    assert!((5_000_000..15_000_000).contains(&copied), "{copied}");
    let of = |start: &str| found.iter().filter(|finding| finding.snippet.starts_with(start)).count();
    assert!(of(".s0") > 50 && of(".t0") == 1 && of(".other") == 2, "each rule has a first one: {} {} {}", of(".s0"), of(".t0"), of(".other"));
    let warnings = warnings.into_inner();
    assert!(warnings.len() == 1 && warnings[0].contains("some were skipped"), "{warnings:?}");
}

#[test]
fn many_declarations_of_a_rule_find_its_selector() {
    let clip = "clip-path:path(ccc);";
    let wash = "background:linear-gradient(#fff,#fff),url(a);";
    let one_rule = format!("{}.a{{{}{}}}", "/**/".repeat(60_000), clip.repeat(12_000), wash.repeat(2_000));
    let found = in_time(&one_rule, "");
    assert_eq!((times("organic-clip-path", &found), times("buried-raster", &found)), (1, 2_000));
}

#[test]
fn many_rules_find_their_selectors() {
    let (clip, wash) = ("clip-path:path(ccc);", "background:linear-gradient(#fff,#fff),url(a);");
    let found = in_time(&many(5_000, |i| format!(".c{i}{{{clip}{wash}}}/* é */.c{i}::before{{position:absolute;left:0;top:0;bottom:0;width:4px;background:red}}")), "");
    assert_eq!((times("organic-clip-path", &found), times("buried-raster", &found)), (5_000, 5_000));
}

#[test]
fn nested_clips_with_many_elements_in_them() {
    let layer = "<div role=menu style='position:absolute;top:100%'>x</div>";
    let body = |layer: &str| format!("{}{}{layer}", "<div class=c>".repeat(480), "<br>".repeat(20_000));
    let css = ".c{position:absolute;overflow:hidden}";
    assert_eq!(times("clipped-overflow-container", &in_time(css, &body(""))), 0);
    assert_eq!(times("clipped-overflow-container", &in_time(css, &body(layer))), 1, "the nearest one");
}

#[test]
fn many_small_texts_in_one_box() {
    let found = in_time(".t{font-size:10px}", &format!("<div class=t>{}</div>", "<span>some small text of a table</span> ".repeat(5_000)));
    assert_eq!(times("tiny-text", &found), 5_000);
}

#[test]
fn many_children_of_one_flex_box() {
    let stripe = "<span style='width:4px;background:#e11d48'></span>";
    let body = format!("<div class=f>{stripe}{}</div>", "<span></span>".repeat(40_000));
    assert_eq!(times("side-tab", &in_time(".f{display:flex;border-radius:12px}", &body)), 1);
}

#[test]
fn many_fields_with_a_pale_placeholder() {
    let css = "input{background-color:#fff}input::placeholder{color:#ddd}";
    let severe = |body: String| {
        let found = in_time_beside(("input{background-color:#fff}input::placeholder{color:#222}", &body), (css, &body));
        let low = found.iter().filter(|finding| finding.antipattern == "low-contrast");
        low.map(|finding| (finding.severity.clone(), 1 + split_more_count(&finding.snippet).1)).collect::<Vec<_>>()
    };
    let unnamed = severe(many(8_000, |i| format!("<input id=i{i} placeholder=Name>")));
    let named = severe(many(4_000, |i| format!("<label for=i{i}>Name</label><b><input id=i{i} placeholder=Name></b>")));
    assert_eq!((unnamed.iter().map(|(_, n)| n).sum::<usize>(), named.iter().map(|(_, n)| n).sum::<usize>()), (8_000, 4_000));
    assert!(unnamed.iter().all(|(severity, _)| severity != "advisory") && named.iter().all(|(severity, _)| severity == "advisory"), "{unnamed:?} {named:?}");
}

#[test]
fn many_cards_in_one_card() {
    let card = "<div class='shadow-lg rounded-lg bg-white border'>";
    let body = |dialog: &str, outer: &str| format!("<div {dialog}>{}{outer}{}", "<div>".repeat(450), format!("{card}text of an inner card</div>").repeat(5_000));
    let found = |dialog: &str| times("nested-cards", &in_time_beside(("", &body(dialog, "<div>")), ("", &body(dialog, card))));
    assert_eq!((found(""), found("role=dialog")), (5_000, 0));
}

#[test]
fn many_controls_in_nested_drawings() {
    // One of them is beside the drawings. Only a card with a caption is asked for its drawings.
    let card = "<div class='shadow-lg rounded-lg bg-white border'>";
    let control = "<g role=button></g>";
    let page = |tag: &str| format!("{card}{card}<figure>{}{}{}{control}<{tag}>caption of it</{tag}></figure>", "<svg>".repeat(450), control.repeat(20_000), "</svg>".repeat(450));
    assert_eq!(times("nested-cards", &in_time_beside(("", &page("p")), ("", &page("figcaption")))), 1);
}

#[test]
fn many_rules_for_the_same_rows() {
    // A stripe that does not paint is left out before its rows are looked up.
    let (plain, stripe, rows) = (".row{border-left:3px solid transparent}".repeat(1_500), ".row{border-left:3px solid #d0342c}".repeat(1_500), "<div class=row>text</div>".repeat(1_500));
    let found = in_time_beside((&plain, &rows), (&stripe, &rows));
    assert_eq!(found.iter().filter(|finding| finding.snippet.contains("stripe on a row or cell")).count(), 1_500);
}

/// Each gradient asks for the selector of its rule: from one reading of the CSS (impeccable#165).
#[test]
fn many_gradients_of_a_legend_find_their_selectors() {
    let css = |gradient: &str| many(5_000, |i| format!(".legend.k{i}{{background:{gradient}(45deg,#c00 0 2px,#fff 2px 4px)}}"));
    let found = in_time_beside((&css("linear-gradient"), ""), (&css("repeating-linear-gradient"), ""));
    assert_eq!(times("repeating-stripes-gradient", &found), 0, "the swatches of a legend are data");
}

/// What exempts a gradient is known for all of them from one reading of the page, by its rule, its element or its legend.
#[test]
fn many_gradients_of_data_marks_find_what_exempts_them() {
    let stripes = |kind: &str, i: usize| format!("background:{kind}(45deg,#c0{i:04x} 0 2px,#fff 2px 4px)");
    let css = |kind: &str, by: &str| many(3_000, |i| match by {
        "class" => format!(".k{i}{{{}}}", stripes(kind, i)),
        "legend" => format!(".k{i}{{{0}}}.legend .l{i}{{{0}}}", stripes(kind, i)),
        _ => String::new(),
    });
    let body = |kind: &str, by: &str| many(3_000, |i| match by {
        "class" => format!("<progress class=k{i}></progress>"),
        "style" => format!("<progress style='{}'></progress>", stripes(kind, i)),
        _ => format!("<div class=k{i}></div>"),
    });
    for by in ["class", "style", "legend"] {
        let (plain, page) = ("linear-gradient", "repeating-linear-gradient");
        let (plain, page) = ((css(plain, by), body(plain, by)), (css(page, by), body(page, by)));
        assert_eq!(times("repeating-stripes-gradient", &in_time_beside((&plain.0, &plain.1), (&page.0, &page.1))), 0, "{by}");
        // One that is on another element too is reported.
        let other = match by {
            "style" => format!("{}<div style='{}'></div>", page.1, stripes("repeating-linear-gradient", 2_999)),
            _ => format!("{}<div class='k2999 other'></div>", page.1),
        };
        let css = if by == "legend" { page.0.replace(".legend", ".other") } else { page.0 };
        assert_eq!(times("repeating-stripes-gradient", &in_time(&css, &other)), 1, "{by}");
    }
}

/// Each gradient that has no end reached to that of the page, and was kept as text: 3.8 GB for 600 KB. In a string, the brackets do not
/// count against the limit for nesting.
#[test]
fn many_gradients_without_an_end_do_not_fill_the_memory() {
    passes_in_a_child("gradients_without_an_end");
}

#[test]
#[ignore = "run by many_gradients_without_an_end_do_not_fill_the_memory"]
fn gradients_without_an_end() {
    let stripes = "repeating-linear-gradient(45deg,#c00 0 2px,#fff 2px 4px)";
    let in_a_string = |rules: String| format!(".hero{{background:{stripes}}}a{{content:\"}}{rules}\"}}");
    let open = many(10_000, |i| format!(".key .l{i}{{background:repeating-linear-gradient(red}}"));
    let nested = format!(".key{{background:{}{}}}", many(10_000, |i| format!("repeating-linear-gradient(#{i:06x},")), ")".repeat(10_000));
    for rules in [open, nested] {
        assert_eq!(times("repeating-stripes-gradient", &in_time(&in_a_string(rules), "")), 1);
    }
    // And those that have one are compared as before.
    let key = format!(".key{{background:{}}}", stripes.replace(',', " ,  "));
    assert_eq!(times("repeating-stripes-gradient", &in_time(&in_a_string(key), "")), 0);
    if cfg!(target_os = "linux") {
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        let peak: usize = status.lines().find_map(|line| line.strip_prefix("VmHWM:")?.trim().strip_suffix(" kB")?.parse().ok()).unwrap();
        assert!(peak < 700 * 1024, "{} MB", peak / 1024);
        eprintln!("peak {} MB", peak / 1024);
    }
    println!("{SCANNED}");
}

/// Rules in a rule that are over the limit for its text are left out, and the scan says so.
#[test]
fn nested_rules_that_are_left_out_are_told() {
    let said = |css: &str| {
        let warnings = std::cell::RefCell::new(Vec::new());
        let warn = |m: &str| warnings.borrow_mut().push(m.to_string());
        let html = format!("<!doctype html><html><head><style>{css}</style></head><body><p>some text</p></body></html>");
        detect_html_source(&html, Path::new("/nonexistent/x.html"), &DetectHtmlOptions { warn: Some(&warn), ..Default::default() });
        warnings.into_inner()
    };
    let nested = |times: usize| format!("{}.a{{{}}}", many(500, |i| format!(".s{i},")), "color:red;i{top:0}".repeat(times));
    assert!(said(&nested(2)).is_empty(), "control");
    let warnings = said(&nested(200));
    assert!(warnings.len() == 1 && warnings[0].contains("CSS selector(s) with their rules") && !warnings[0].contains(" 0 CSS selector(s)"), "{warnings:?}");
}

/// What is known of the rows of a selector is kept by its name as it is written, with its state.
#[test]
fn each_rule_for_a_row_in_a_state_is_found() {
    let css = "tr:hover{border-left:3px solid #d0342c}tr:hover{border-left:4px solid #2563eb}th:hover{border-left:3px solid red}th:hover{border-left:4px solid red}";
    let (found, _) = timed(css, "<table><tr><td>text</td></tr></table>");
    let stripes: Vec<&str> = found.iter().map(|finding| finding.snippet.as_str()).filter(|snippet| snippet.contains("stripe on a row or cell")).collect();
    assert!(stripes.len() == 2 && stripes[0].contains("3px") && stripes[1].contains("4px"), "the page has no th: {stripes:?}");
}

#[test]
fn many_texts_over_a_long_gradient_and_many_fills() {
    let stops: Vec<String> = (0..4_000).map(|i| format!("#{:06x}", 0x101010 + i)).collect();
    let css = format!("body{{background:linear-gradient({})}}div{{background:rgba(0,0,0,.01)}}b{{color:#222}}", stops.join(","));
    let found = in_time(&css, &format!("{}{}", "<div>".repeat(480), "<b>some text that is long enough</b>".repeat(2_000)));
    assert_eq!(times("low-contrast", &found), 2_000);
}

#[test]
fn many_sizes_of_text_over_many_fills() {
    // The dark strip is as high as a text of 15px: the larger ones are on the page, which the fills leave light.
    let css = "body{background:linear-gradient(#111,#121212) no-repeat 0 100% / 100% 15px}div{background:rgba(0,0,0,.001)}b{color:#222}";
    let page = format!("{}{}", "<div>".repeat(480), many(5_000, |i| format!("<b style='font-size:{}px'>some text that is long enough</b>", 13.0 + i as f64 * 0.001)));
    // Its time says nothing: the old code read this page as fast. What it holds is the count, which is less if sizes share an answer.
    let (found, _) = timed(css, &page);
    assert_eq!(times("low-contrast", &found), 2_001);
}
