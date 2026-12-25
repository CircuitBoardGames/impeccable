//! Manual copy edits (staged browser copy edits): the buffer, evidence
//! gathering, the AI batch commit, and the server-side apply controller.
//! JS: live/manual-edits-buffer.mjs, live-manual-edit-evidence.mjs,
//! live-commit-manual-edits.mjs, live-copy-edit-agent.mjs,
//! live/manual-apply.mjs, live/manual-edit-routes.mjs (routes live in
//! `live_server`).

pub mod apply;
pub mod buffer;
pub mod commit;
pub mod evidence;
mod late;

use crate::util::jsp;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Map, Value};

/// A file before an apply: whether it is there, and what it holds. A rollback removes one that was not there, so one that cannot be
/// read or looked for counts as there, without content. Under a file there is nothing.
fn before_an_apply(path: &str) -> (bool, Option<Vec<u8>>) {
    match std::fs::read(path) {
        Ok(bytes) => (true, Some(bytes)),
        Err(e) => (!matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory), None),
    }
}

/// What a rollback keeps of a file: its text as `content`, and for one that is not UTF-8 also its `bytes` in base64, which the
/// text cannot give back (impeccable#62).
fn content_to_keep(bytes: &[u8]) -> Map<String, Value> {
    let text = String::from_utf8_lossy(bytes);
    let mut kept = Map::new();
    if matches!(text, std::borrow::Cow::Owned(_)) {
        kept.insert("bytes".into(), json!(crate::util::base64_encode(bytes)));
    }
    kept.insert("content".into(), json!(text));
    kept
}

/// The file that `content_to_keep` was given. None if nothing was kept.
fn content_to_restore(kept: &Value) -> Option<Vec<u8>> {
    let member = |name: &str| kept.get(name).and_then(Value::as_str);
    member("bytes").map(crate::util::base64_decode).or_else(|| member("content").map(|text| text.as_bytes().to_vec()))
}

static HEADER_MARKERS: Lazy<Vec<Regex>> = Lazy::new(|| {
    vec![
        Regex::new(r"(?i)@generated\b").unwrap(),
        Regex::new(r"\bGENERATED\s+FILE\b").unwrap(),
        Regex::new(r"(?i)\bAUTO-?GENERATED\b").unwrap(),
        Regex::new(r"(?i)\bDO\s+NOT\s+EDIT\b").unwrap(),
    ]
});

/// JS: lib/is-generated.mjs isGeneratedFile(filePath, { cwd }). Gitignored
/// (via `git check-ignore --quiet`, argv form) or a generated-file header
/// marker within the first 300 bytes.
pub fn is_generated_file(file_path: &str, cwd: &str) -> bool {
    let abs = if jsp::is_absolute(file_path) {
        file_path.to_string()
    } else {
        jsp::resolve(cwd, &[file_path])
    };
    if is_git_ignored(&abs, cwd) {
        return true;
    }
    has_generated_header(&abs)
}

fn is_git_ignored(abs: &str, cwd: &str) -> bool {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["check-ignore", "--quiet", abs])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    impeccable_common::proc::hide_window(&mut cmd);
    let status = cmd.status();
    matches!(status, Ok(s) if s.success())
}

fn has_generated_header(abs: &str) -> bool {
    use std::io::Read;
    let Ok(mut f) = std::fs::File::open(abs) else {
        return false;
    };
    let mut buf = [0u8; 300];
    let mut read = 0usize;
    // Node's readSync may return fewer bytes; loop like a full read.
    while read < buf.len() {
        match f.read(&mut buf[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(_) => return false,
        }
    }
    let head = String::from_utf8_lossy(&buf[..read]);
    HEADER_MARKERS.iter().any(|re| re.is_match(&head))
}
