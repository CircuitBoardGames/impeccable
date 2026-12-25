//! What recurses once for each level of a file must not end the process when the file is nested deep: `:has` in the page's own CSS
//! (impeccable#153), and brackets in the CSS (impeccable#156). Below them, files that kept the scan busy.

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
    (found.into_iter().map(|finding| finding.antipattern).collect(), warnings.get())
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
        (found.iter().filter(|finding| finding.antipattern == "low-contrast").count(), warnings.get())
    };
    assert_eq!((scan(""), scan(".a~li{color:#000000;background-color:#ffffff}")), ((1, 0), (0, 0)));
}

/// impeccable#160: the selectors of a rule share its declarations, and what they set together is bounded. The rule after them still counts.
#[test]
fn a_long_list_with_many_declarations_ends_soon() {
    const LOW: &str = "{color:#777777;background-color:#888888}";
    // How many texts have a low contrast, and the numbers of the warnings: rules and `style` attributes.
    let scan = |css: &str, body: &str| {
        let warnings = std::cell::RefCell::new(Vec::new());
        let warn = |m: &str| warnings.borrow_mut().push(m.to_string());
        let options = DetectHtmlOptions { warn: Some(&warn), ..Default::default() };
        let html = format!("<!doctype html><html><head><style>{css} p{LOW}</style></head><body>{body}<p>some text that is long enough</p></body></html>");
        let found = detect_html_source(&html, Path::new("/nonexistent/x.html"), &options);
        let numbers: Vec<usize> = warnings.into_inner().iter().flat_map(|m| m.split(' ')).filter_map(|word| word.parse().ok()).collect();
        (found.iter().filter(|finding| finding.antipattern == "low-contrast").count(), numbers)
    };
    let list = |one: &str, n: usize| vec![one; n].join(",");
    let link = "<a>some other text of enough length</a>";
    assert_eq!(scan(&format!("{}{{{}}}", list("a", 5_000), "margin-top:1px;".repeat(5_000)), link), (1, vec![]));
    assert_eq!(scan(&format!("{}{{{}}}", list("a::before", 5_000), "margin-top:1px;".repeat(5_000)), link), (1, vec![]));
    // What a rule paints before an element is read once, not for each selector.
    assert_eq!(scan(&format!("{}{{position:absolute;inset:{}}}", list("a::before", 5_000), "0 ".repeat(20_000)), link), (1, vec![]));
    // The rules that do not fit are counted, and a small one for the same element is still read.
    let many = format!("{}{{{}}}", list("a", 5_000), (0..5_000).map(|i| format!("--a{i}:1;")).collect::<String>());
    let (low, numbers) = scan(&format!("{many} a{LOW}"), link);
    assert!(low == 2 && numbers.len() == 2 && (1..5_000).contains(&numbers[0]) && numbers[1] == 0, "{low} {numbers:?}");
    // What the rules leave is less than one selector takes, and these `style` attributes ask for more together, not each.
    let styled = format!("<b style='{}'>x</b>", (0..100).map(|i| format!("--b{i}:1;")).collect::<String>()).repeat(60);
    let (_, numbers) = scan(&many, &format!("{link}{styled}"));
    assert!(numbers.len() == 2 && numbers[0] > 0 && (1..60).contains(&numbers[1]), "{numbers:?}");
    assert_eq!(scan("", &styled), (1, vec![]));
    // A long value counts with its length.
    let long = |n: usize| scan(&format!("{}{{--a:{}}}", list("a", n), "x".repeat(200_000)), link).1;
    assert!(long(8_000)[0] > 0 && long(800).is_empty());
}
