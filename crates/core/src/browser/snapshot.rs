//! The snapshot DOM and its one-shot findings run. Everything except the
//! run itself lives in `impeccable_foundation::browser::snapshot`; this
//! module re-exports it under the path callers already use and adds
//! [`collect_findings_from_snapshot`], which drives the browser driver.

pub use impeccable_foundation::browser::snapshot::*;

/// A one-shot findings run over a snapshot: parse, collect, serialize.
/// `Err(needs)` when the run asked for hit tests the snapshot lacked; supply
/// them (`hits` in the snapshot or [`SnapshotDom::add_facts`]) and run again.
pub fn collect_findings_from_snapshot(
    dom: &SnapshotDom,
    config: &super::BrowserConfig,
) -> Result<super::driver::CollectResult, Needs> {
    dom.reset_memo();
    let out = super::driver::collect_browser_findings(dom, config);
    if dom.has_needs() {
        return Err(dom.take_needs());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::Dom;

    /// Every child id names an element whose parent is the lister, each
    /// element is listed at most once, and every parent chain ends. Bounded,
    /// so on a cyclic graph it fails instead of spinning.
    fn assert_forest(s: &Snapshot) {
        let n = s.els.len() as u32;
        let mut listed = vec![0u32; n as usize + 1];
        for (i, node) in s.els.iter().enumerate() {
            let id = i as u32 + 1;
            for &c in &node.children {
                assert!((1..=n).contains(&c), "child {c} of {id} names no element");
                assert_eq!(s.els[c as usize - 1].parent, Some(id));
                listed[c as usize] += 1;
            }
            let mut cur = node.parent;
            let mut steps = 0;
            while let Some(p) = cur {
                assert!((1..=n).contains(&p), "parent {p} of {id} names no element");
                steps += 1;
                assert!(steps <= n, "the parent chain of {id} loops");
                cur = s.els[p as usize - 1].parent;
            }
        }
        assert!(listed.iter().all(|&k| k <= 1), "an element has two parents");
        for root in [s.document_element, s.body].into_iter().flatten() {
            assert!((1..=n).contains(&root), "root {root} names no element");
        }
    }

    /// Tickets #32 and #33: a whole findings run over malformed id graphs.
    #[test]
    fn malformed_snapshots_run_every_rule_without_panic_or_hang() {
        for json in [
            // #32: a child id past the end.
            r#"{"documentElement":1,"els":[{"t":"HTML","c":[2]}]}"#,
            // A child id of 0; `documentElement` and `body` out of range.
            r#"{"documentElement":1,"body":7,"els":[{"t":"HTML","c":[0]}]}"#,
            r#"{"documentElement":5,"body":0,"els":[{"t":"HTML"},{"t":"BODY"}]}"#,
            // #33: a child cycle.
            r#"{"documentElement":1,"body":2,"els":[{"t":"HTML","c":[2]},{"t":"BODY","c":[1]}]}"#,
            // An element that is its own child.
            r#"{"documentElement":1,"body":2,"els":[{"t":"HTML","c":[2]},{"t":"BODY","c":[2,"x"]}]}"#,
            // An element listed by two parents.
            r#"{"documentElement":1,"body":3,"els":[{"t":"HTML","c":[2,3]},
              {"t":"HEAD","c":[4]},{"t":"BODY","c":[4]},{"t":"P","c":["y"]}]}"#,
            // A parent loop away from the root.
            r#"{"documentElement":1,"body":2,"els":[{"t":"HTML","c":[2]},{"t":"BODY"},
              {"t":"P","c":[4,"x"]},{"t":"B","c":[3,"y"]}]}"#,
        ] {
            let d = SnapshotDom::from_json(json).expect("snapshot json");
            assert_forest(&d.snap);
            let _ = collect_findings_from_snapshot(&d, &Default::default());
            for el in 0..=d.snap.len() as u32 + 1 {
                let _ = d.text_content(el);
                let _ = d.closest(el, "html");
                let _ = d.contains(1, el);
                let _ = d.query_all(Some(el), "*");
            }
        }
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

    /// The hidden-text measure walks ancestors as deep as the tree goes: a
    /// loop, not one stack frame per level. The walk runs in a child process,
    /// so a measure that recursed again overflows the child's stack and fails
    /// this test, not the test binary.
    #[test]
    fn hidden_text_measure_walks_a_deep_tree_without_recursion() {
        run_in_child("hidden_text_measure_walks_a_deep_tree_without_recursion_in_child");
    }

    /// The chain is short and the stack small: the measure's `body *` query
    /// matches each element by walking its ancestors up to BODY, so its time
    /// grows with the square of the depth (4 000 levels took 4 s). The
    /// recursive `state_of` overflowed this stack between 200 and 300 levels
    /// in a debug build.
    #[test]
    #[ignore = "run by hidden_text_measure_walks_a_deep_tree_without_recursion, in a child process"]
    fn hidden_text_measure_walks_a_deep_tree_without_recursion_in_child() {
        if std::env::var_os(IN_CHILD).is_none() {
            return;
        }
        const DEPTH: u32 = 1_000;
        const STACK: usize = 128 * 1024;
        let mut els = vec![
            r#"{"t":"HTML","c":[2]}"#.to_string(),
            r#"{"t":"BODY","c":[3]}"#.to_string(),
        ];
        els.extend((3..DEPTH).map(|id| format!(r#"{{"t":"DIV","c":[{}]}}"#, id + 1)));
        els.push(r#"{"t":"P","c":["deep"]}"#.to_string());
        let json = format!(
            r#"{{"documentElement":1,"body":2,"els":[{}]}}"#,
            els.join(",")
        );
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(move || {
                let d = SnapshotDom::from_json(&json).expect("snapshot json");
                let m = crate::browser::page_checks::measure_hidden_text_dom(&d);
                assert_eq!(m.total_chars, 4.0);
            })
            .expect("spawn")
            .join()
            .expect("walk finished");
        println!("{WALKED}");
    }
    /// impeccable#158: a selector of the page's own CSS is asked of the page. One that is nested deep, or has thousands of combinators with
    /// as many elements to match, overflowed the stack in the `selectors` library, so it runs in a child process.
    #[test]
    fn a_page_with_a_selector_too_deep_is_scanned() {
        run_in_child("a_page_with_a_selector_too_deep_is_scanned_in_child");
    }

    #[test]
    #[ignore = "run by a_page_with_a_selector_too_deep_is_scanned, in a child process"]
    fn a_page_with_a_selector_too_deep_is_scanned_in_child() {
        if std::env::var_os(IN_CHILD).is_none() {
            return;
        }
        // The main thread has 1 MiB on Windows. A debug build needs more of it for a selector that is just not too deep.
        const STACK: usize = if cfg!(debug_assertions) { 2 } else { 1 } * 1024 * 1024;
        let deep = |is: &str, n: usize| format!("{}p{}", is.repeat(n), ")".repeat(n));
        let row = |n: usize| format!("i{}", "+i".repeat(n));
        let stripes = |selector: &str| format!("{selector}{{background:repeating-linear-gradient(45deg,red,red 1px,blue 2px)}}");
        let scan = move |css: String| {
            // An overflow says nothing itself: the last of these lines is the one that did it.
            println!("{} bytes of {}", css.len(), &css[..css.len().min(12)]);
            const SIBLINGS: u32 = 5_001;
            let ids: Vec<String> = (3..4 + SIBLINGS).map(|id| id.to_string()).collect();
            let html = serde_json::json!(format!("<html><head><style>{css}</style></head><body></body></html>"));
            let json = format!(
                r#"{{"documentElement":1,"body":2,"html":{html},"els":[{{"t":"HTML","c":[2]}},{{"t":"BODY","c":[{}]}},{{"t":"P"}}{}]}}"#,
                ids.join(","),
                r#",{"t":"I"}"#.repeat(SIBLINGS as usize)
            );
            let walk = move || {
                let d = SnapshotDom::from_json(&json).expect("snapshot json");
                crate::browser::driver::scoped_html_pattern_findings(&d).iter().filter(|f| f.type_ == "repeating-stripes-gradient").count()
            };
            std::thread::Builder::new().stack_size(STACK).spawn(walk).expect("spawn").join().expect("walk finished")
        };
        // What is not too deep and not too long is still asked.
        for selector in [deep(":is(", 64), row(128)] {
            assert_eq!(scan(stripes(&selector)), 1, "{}", &selector[..20]);
        }
        for selector in [deep(":is(", 50_000), deep(":\\69s(", 50_000), deep(":not(", 50_000), row(5_000), row(100_000)] {
            assert_eq!(scan(stripes(&selector)), 0, "{}", &selector[..20]);
            assert_eq!(scan(stripes(&selector) + &stripes("p")), 1, "the next rule counts: {}", &selector[..20]);
        }
        println!("{WALKED}");
    }

    /// impeccable#158: what a hidden box asks of the page is read once: the triggers of the tab panels, and how much text there is.
    #[test]
    fn many_hidden_boxes_are_measured_in_time() {
        const BOXES: usize = 4_000;
        let measure = |attrs: &dyn Fn(usize) -> String, style: &str, rect: &str, more: String| {
            let mut els = vec![String::new(), String::new()];
            let mut add = |el: String| els.push(el);
            (0..BOXES).for_each(|i| add(format!(r#"{{"t":"DIV","a":[{}],"s":{style},"r":{rect},"c":["some text"]}}"#, attrs(i))));
            (0..BOXES).for_each(|i| add(format!(r#"{{"t":"A","a":[["id","t{i}"],["aria-controls","p{i} q{i}"],["aria-selected","{}"]],"s":[0,3,5]}}"#, i % 2 == 0)));
            add(format!(r#"{{"t":"P","s":[0,3,5],"c":["{more}"]}}"#));
            let ids: Vec<String> = (3..=els.len()).map(|id| id.to_string()).collect();
            els[0] = r#"{"t":"HTML","c":[2]}"#.to_string();
            // Without an opacity of its own the body counts as hidden, and all that is in it.
            els[1] = format!(r#"{{"t":"BODY","s":[0,3,5],"c":[{}]}}"#, ids.join(","));
            let json = format!(
                r#"{{"innerWidth":100,"innerHeight":100,"styleProps":["opacity","position","visibility"],"strings":["1","0","fixed","static","hidden","visible"],"documentElement":1,"body":2,"els":[{}]}}"#,
                els.join(",")
            );
            let d = SnapshotDom::from_json(&json).expect("snapshot json");
            let start = std::time::Instant::now();
            let measured = crate::browser::page_checks::measure_hidden_text_dom(&d);
            assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
            measured.hidden_chars
        };
        // Each second panel is the one its tab marks open, by the id of either: its text should be seen. The other half is closed.
        let half = (BOXES / 2 * "some text".len()) as f64;
        assert_eq!(measure(&|i| format!(r#"["role","tabpanel"],["id"," p{i}"]"#), "[1,3,5]", "[0,0,10,10]", String::new()), half);
        assert_eq!(measure(&|i| format!(r#"["role","tabpanel"],["aria-labelledby","x t{i}"]"#), "[1,3,5]", "[0,0,10,10]", String::new()), half);
        // A hidden layer over the whole page waits to open, unless it holds half of the text.
        assert_eq!(measure(&|_| String::new(), "[0,2,4]", "[0,0,100,100]", "x".repeat(400_000)), 0.0);
        assert_eq!(measure(&|_| String::new(), "[0,2,4]", "[0,0,50,100]", "x".repeat(400_000)), 2.0 * half);
    }
}
