//! A `sourceHint` from the page reaches the evidence and the applier's batch
//! only when its file exists inside the project.

use impeccable_live::manual_edits::apply::compact_manual_apply_batch;
use impeccable_live::manual_edits::buffer::{write_buffer, Buffer};
use impeccable_live::manual_edits::evidence::build_manual_edit_evidence;
use impeccable_live::util::Env;
use serde_json::{json, Value};

#[test]
fn only_hints_to_project_files_are_kept() {
    let base = std::env::temp_dir().join(format!("impeccable-hint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let root = base.join("project");
    let outside = base.join("outside-marker");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(outside.join("sub")).unwrap();
    std::fs::write(root.join("src/page.html"), "<h1>Old title</h1>\n").unwrap();
    std::fs::write(root.join("page.html"), "<h1>Root decoy</h1>\n").unwrap();
    std::fs::write(outside.join("page.html"), "<h1>Old title</h1>\n").unwrap();
    let absolute = outside.join("page.html").to_string_lossy().into_owned();

    // What is left of each. Upstream leaves null of a file that may not be named; here the reason is left, so that the agent knows
    // why it searches by the text, and nothing else (impeccable#103). A `loc` that is no place is dropped, not read in part.
    let outside_project = json!({ "status": "outside_project" });
    let file_missing = json!({ "status": "file_missing" });
    let mut hints = vec![
        (json!({ "file": absolute, "line": 1 }), outside_project.clone()),
        (json!({ "file": "../outside-marker/page.html", "line": 1 }), outside_project.clone()),
        (json!({ "file": "~/outside-marker/page.html", "line": 1 }), outside_project.clone()),
        (json!({ "file": format!("file://{absolute}"), "line": 1 }), file_missing),
        (json!({ "file": "", "loc": format!("{absolute}:1") }), Value::Null),
        (json!({ "file": [absolute], "line": 1 }), Value::Null),
        (json!(format!("{absolute}:1")), Value::Null),
        (json!({ "file": "./src/page.html", "loc": "1:1 outside-marker", "note": "outside-marker" }), json!({ "file": "src/page.html" })),
        (json!({ "file": "./src/page.html", "loc": "1:1", "line": 1, "column": 1 }), json!({ "file": "src/page.html", "loc": "1:1", "line": 1, "column": 1 })),
    ];
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
        std::os::unix::fs::symlink(outside.join("sub"), root.join("linked-sub")).unwrap();
        hints.insert(0, (json!({ "file": "linked/page.html", "line": 1 }), outside_project.clone()));
        // Symlink + `..`: lexical normalization would turn this into `page.html` (which
        // exists in `root`), while the OS opens `outside-marker/page.html` outside `root`.
        hints.insert(1, (json!({ "file": "linked-sub/../page.html", "line": 1 }), outside_project));
    }
    let ops: Vec<Value> = hints
        .iter()
        .map(|(hint, _)| json!({
            "ref": "h1",
            "tag": "h1",
            "originalText": "Old title",
            "newText": "New title",
            "sourceHint": hint,
            "supersededOp": {
                "ref": "h1",
                "sourceHint": { "file": absolute, "line": 2 }
            }
        }))
        .collect();

    let cwd = root.to_string_lossy().into_owned();
    let env = Env::new();
    let entry = json!({ "id": "entry001", "pageUrl": "http://localhost/", "ops": ops });
    write_buffer(&cwd, &env, &Buffer { entries: vec![entry.clone()] }).unwrap();

    let evidence = build_manual_edit_evidence(&cwd, &env, None);
    let batch = compact_manual_apply_batch(&evidence, &cwd);
    let raw_batch = compact_manual_apply_batch(&json!({ "entries": [entry] }), &cwd);
    for built in [&evidence, &batch, &raw_batch] {
        assert!(!built.to_string().contains("outside-marker"), "{built}");
        for (index, (hint, left)) in hints.iter().enumerate() {
            assert_eq!(&built["entries"][0]["ops"][index]["sourceHint"], left, "{hint}");
        }
    }
    let _ = std::fs::remove_dir_all(&base);
}
