//! impeccable#153: `:has` in the page's own CSS recurses once for each level, so a file nested deep enough ended the process.

use impeccable_html::{detect_html_source, DetectHtmlOptions};
use std::path::Path;
use std::process::Command;

/// What the test in the child prints at its end. A pass alone does not say that it ran.
const SCANNED: &str = "scanned in the child process";

/// A stack that overflows ends its process, so the scan is in a child. Its stack is of a fixed size: without the limit for the depth it
/// overflows in a release build too, whatever `RUST_MIN_STACK` is here.
#[test]
fn a_deep_file_with_has_in_its_css_is_scanned() {
    let out = Command::new(std::env::current_exe().expect("the test binary"))
        .args(["in_child", "--exact", "--ignored", "--nocapture"])
        .env("RUST_MIN_STACK", (1024 * 1024).to_string())
        .output()
        .expect("run the test binary");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && stdout.contains(SCANNED), "{}\n{stdout}{}", out.status, String::from_utf8_lossy(&out.stderr));
}

#[test]
#[ignore = "run by a_deep_file_with_has_in_its_css_is_scanned"]
fn in_child() {
    let scan = |depth: usize| {
        let open = "<span>".repeat(depth);
        let html = format!(
            "<!doctype html><html><head><style>span:has(p){{color:red}}</style></head><body>{open}\
             <p style='color:#777777;background-color:#888888'>some text that is long enough</p></body></html>"
        );
        let found = detect_html_source(&html, Path::new("/nonexistent/x.html"), &DetectHtmlOptions::default());
        found.into_iter().map(|finding| finding.antipattern).collect::<Vec<_>>()
    };
    let shallow = scan(3);
    assert!(shallow.contains(&"low-contrast".to_string()), "{shallow:?}");
    assert_eq!(scan(10_000), shallow, "what is too deep is still looked at");
    println!("{SCANNED}");
}
