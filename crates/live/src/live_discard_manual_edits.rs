//! JS: live-discard-manual-edits.mjs -> `impeccable
//! live-discard-manual-edits`. Drops pending manual edits from the buffer.
//! A live server that runs does it, as for the page: it gives back what an
//! apply has changed. Without one no source file is touched.

use crate::event_validation::truthy;
use crate::live_commit_manual_edits::arg_val;
use crate::manual_edits::buffer::{read_buffer, remove_entries, truncate_buffer};
use crate::util::{eprintln, json_compact, println};
use impeccable_common::Io;
use serde_json::{json, Map, Value};

/// The copies of the applies that ended, but for the one that the answer names itself: with the edits of all pages gone, there can be
/// one for each page (impeccable#151).
fn other_copies(answer: &Value) -> Vec<Value> {
    let events = answer["canceledApplyEvents"].as_array().into_iter().flatten();
    let others = events.filter(|event| event["beforeRollbackIn"].is_string() && event["beforeRollbackIn"] != answer["beforeRollbackIn"]);
    others.map(|event| json!({ "beforeRollbackIn": event["beforeRollbackIn"], "changedFiles": event["changedFiles"] })).collect()
}

pub fn run(args: &[String], io: &mut Io) -> i32 {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println(
            io,
            "Usage: impeccable live-discard-manual-edits [--page-url=<url>]",
        );
        return 0;
    }
    if let Err(code) = crate::roots::refuse_linked_state(io) {
        return code;
    }

    let cwd = io.cwd.to_string_lossy().into_owned();
    let env = io.env.clone();
    let page_url_filter = arg_val(args, "--page-url");

    let page = page_url_filter.as_str().filter(|url| !url.is_empty());
    if page.is_some() || !truthy(Some(&page_url_filter)) {
        let asked = crate::server::post_discard(&cwd, &env, page);
        if asked == Some(None) {
            eprintln(io, "[impeccable] the live server did not do the discard: only the list is changed, and an apply that runs can go on.");
        }
        if let Some(answer) = asked.flatten() {
            let mut m = Map::new();
            for key in ["discarded", "entries", "totalCount", "rollbackFailures", "keptIn", "beforeRollbackIn", "changedFiles", "unreadApply"] {
                if let Some(value) = answer.get(key) {
                    m.insert(key.into(), value.clone());
                }
            }
            let others = other_copies(&answer);
            if !others.is_empty() {
                m.insert("alsoKept".into(), json!(others));
            }
            println(io, &json_compact(&Value::Object(m)));
            return 0;
        }
    }

    let buffer = read_buffer(&cwd, &env);
    let failed = |message: String, io: &mut Io| {
        eprintln(io, &json_compact(&json!({ "error": "discard_failed", "message": message })));
        1
    };
    let (entries, discarded) = if truthy(Some(&page_url_filter)) {
        let matches = |entry: &Value| entry.get("pageUrl") == Some(&page_url_filter);
        let entries: Vec<Value> = buffer
            .entries
            .iter()
            .filter(|e| matches(e))
            .cloned()
            .collect();
        let discarded = match remove_entries(&cwd, &env, matches) {
            Ok(n) => n,
            Err(message) => return failed(message, io),
        };
        (entries, discarded)
    } else {
        let entries = buffer.entries.clone();
        let discarded = match truncate_buffer(&cwd, &env) {
            Ok(n) => n,
            Err(message) => return failed(message, io),
        };
        (entries, discarded)
    };

    let remaining: usize = read_buffer(&cwd, &env)
        .entries
        .iter()
        .map(|e| {
            e.get("ops")
                .and_then(|o| o.as_array())
                .map(|a| a.len())
                .unwrap_or(0)
        })
        .sum();

    let mut m = Map::new();
    m.insert("discarded".into(), json!(discarded));
    m.insert("entries".into(), Value::Array(entries));
    m.insert("totalCount".into(), json!(remaining));
    println(io, &json_compact(&Value::Object(m)));
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_copies_of_the_other_pages_are_named() {
        let of = |place: &str, file: &str| json!({ "id": "a", "beforeRollbackIn": place, "changedFiles": [file] });
        let answer = json!({ "beforeRollbackIn": "one", "changedFiles": ["a.html"], "canceledApplyEvents": [of("one", "a.html"), of("two", "b.html"), { "id": "c" }] });
        assert_eq!(json!(other_copies(&answer)), json!([{ "beforeRollbackIn": "two", "changedFiles": ["b.html"] }]));
        assert!(other_copies(&json!({ "discarded": 1 })).is_empty());
    }
}
