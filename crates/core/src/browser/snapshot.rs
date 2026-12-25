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
}
