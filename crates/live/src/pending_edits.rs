//! JS: live/manual-edits-buffer.mjs, the read half wrap uses
//! (`readBuffer`). Every write goes through `manual_edits::buffer`, under
//! the buffer lock.

use crate::paths::live_dir;
use crate::util::{jsp, safe_read, Env};
use serde_json::Value;

pub const BUFFER_VERSION: i64 = 1;
const BUFFER_FILENAME: &str = "pending-manual-edits.json";

/// JS: getBufferPath(cwd)
pub fn buffer_path(cwd: &str, env: &Env) -> String {
    jsp::join(&[&live_dir(cwd, env), BUFFER_FILENAME])
}

/// JS: readBuffer(cwd) (non-strict): the entries array, or empty when the
/// file is missing, unparsable, or not shaped `{ entries: [...] }`.
pub fn read_buffer(cwd: &str, env: &Env) -> Vec<Value> {
    let path = buffer_path(cwd, env);
    let Some(raw) = safe_read(&path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    match parsed.get("entries") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}
