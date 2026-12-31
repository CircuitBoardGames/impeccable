//! JS: live/manual-apply.mjs. The chat-routed Apply controller: mints
//! `manual_edit_apply` events, waits for the agent's structured reply,
//! validates it, keeps pre-apply file snapshots for rollback, and owns the
//! commit transaction record.

use crate::paths::live_dir;
use crate::random::random_id8;
use crate::server_state::{
    lock, now_i64, truthy, ApplyDeferred, FileSnapshot, Shared, TimedOutApply,
};
use crate::util::{
    exists, iso_now, json_pretty, jsp, read_dir_names_raw, read_json, Env,
};
use serde_json::{json, Map, Value};
use std::sync::mpsc::channel;
use std::time::Duration;

const DEFAULT_MANUAL_EDIT_APPLY_CHUNK_SIZE: i64 = 3;
const MIN_MANUAL_EDIT_APPLY_CHUNK_SIZE: i64 = 1;
const MAX_MANUAL_EDIT_APPLY_CHUNK_SIZE: i64 = 20;
const MANUAL_APPLY_COMPACT_TEXT_LIMIT: usize = 240;
const MANUAL_APPLY_COMPACT_NEARBY_LIMIT: usize = 4;

fn env_number(env: &Env, key: &str, default: f64) -> f64 {
    // JS: Number(process.env.X || default)
    match env.get(key).filter(|v| !v.is_empty()) {
        Some(v) => {
            let n = impeccable_core::js::string_to_number(v);
            if n.is_nan() {
                f64::NAN
            } else {
                n
            }
        }
        None => default,
    }
}

pub fn apply_event_hard_timeout_ms(env: &Env) -> f64 {
    env_number(
        env,
        "IMPECCABLE_LIVE_APPLY_EVENT_HARD_TIMEOUT_MS",
        150_000.0,
    )
}

pub fn apply_event_soft_deadline_ms(env: &Env) -> Value {
    let n = env_number(
        env,
        "IMPECCABLE_LIVE_APPLY_EVENT_SOFT_DEADLINE_MS",
        120_000.0,
    );
    if n.is_nan() {
        Value::Null
    } else {
        crate::util::js_num(n)
    }
}

/// JS: manualEditApplyChunkSize(env)
pub fn manual_edit_apply_chunk_size(env: &Env) -> i64 {
    let raw = match env.get("IMPECCABLE_LIVE_MANUAL_EDIT_CHUNK_SIZE") {
        Some(v) => impeccable_core::js::string_to_number(v),
        None => f64::NAN,
    };
    if !raw.is_finite() {
        return DEFAULT_MANUAL_EDIT_APPLY_CHUNK_SIZE;
    }
    let size = raw.trunc() as i64;
    size.clamp(
        MIN_MANUAL_EDIT_APPLY_CHUNK_SIZE,
        MAX_MANUAL_EDIT_APPLY_CHUNK_SIZE,
    )
}

fn arr(v: Option<&Value>) -> &[Value] {
    match v {
        Some(Value::Array(a)) => a.as_slice(),
        _ => &[],
    }
}

fn entries_of(batch: &Value) -> &[Value] {
    arr(batch.get("entries"))
}

/// JS: countManualApplyOps(entriesOrBatch)
pub fn count_manual_apply_ops(entries_or_batch: &Value) -> usize {
    let entries: &[Value] = match entries_or_batch {
        Value::Array(a) => a,
        other => arr(other.get("entries")),
    };
    entries.iter().map(|e| arr(e.get("ops")).len()).sum()
}

/// JS: manualApplyEvidenceDir(cwd)
pub fn manual_apply_evidence_dir(cwd: &str, env: &Env) -> String {
    jsp::join(&[&live_dir(cwd, env), "manual-edit-evidence"])
}

/// impeccable#103: whether `.impeccable/live/<name>` is no link and in none, from the project root down. A checkout can commit
/// one to a folder of another project, and the server then writes and removes files there.
fn live_folder_is_real(name: &str, cwd: &str, env: &Env) -> bool {
    let root = jsp::dirname(&crate::paths::impeccable_dir(cwd, env));
    crate::svelte_component::session_root_inside(&root, &format!(".impeccable/live/{name}"))
}

/// JS: writeManualApplyEvidence(eventId, batch, cwd)
pub fn write_manual_apply_evidence(event_id: &str, batch: &Value, cwd: &str, env: &Env) -> String {
    let name = format!("{event_id}.json");
    let root = jsp::dirname(&crate::paths::impeccable_dir(cwd, env));
    let rel = format!(".impeccable/live/manual-edit-evidence/{name}");
    let _ = crate::util::write_state_file(&root, &rel, &format!("{}\n", json_pretty(batch)));
    jsp::join(&[&manual_apply_evidence_dir(cwd, env), &name])
}

/// JS: normalizeManualApplyEvidencePath(evidencePath, cwd)
pub fn normalize_manual_apply_evidence_path(
    evidence_path: Option<&Value>,
    cwd: &str,
    env: &Env,
) -> Option<String> {
    let p = evidence_path?.as_str()?;
    if p.is_empty() {
        return None;
    }
    let full = if jsp::is_absolute(p) {
        p.to_string()
    } else {
        jsp::resolve(cwd, &[p])
    };
    let dir = manual_apply_evidence_dir(cwd, env);
    let rel = jsp::relative("/", &dir, &full);
    if rel.is_empty() || rel.starts_with("..") || jsp::is_absolute(&rel) {
        return None;
    }
    if jsp::extname(&rel) != ".json" {
        return None;
    }
    Some(full)
}

/// JS: removeManualApplyEvidence(evidencePath, cwd)
pub fn remove_manual_apply_evidence(evidence_path: Option<&Value>, cwd: &str, env: &Env) -> bool {
    match normalize_manual_apply_evidence_path(evidence_path, cwd, env) {
        Some(full) if live_folder_is_real("manual-edit-evidence", cwd, env) => std::fs::remove_file(full).is_ok(),
        _ => false,
    }
}

fn truncate_text(value: Option<&Value>, max: usize) -> Value {
    match value {
        Some(Value::String(s)) => {
            if s.encode_utf16().count() > max {
                let u: Vec<u16> = s.encode_utf16().take(max).collect();
                Value::String(String::from_utf16_lossy(&u))
            } else {
                Value::String(s.clone())
            }
        }
        Some(v) if truthy(Some(v)) => v.clone(),
        _ => Value::Null,
    }
}

fn compact_context(value: Option<&Value>) -> Value {
    let Some(v) = value.filter(|v| v.is_object()) else {
        return Value::Null;
    };
    let mut m = Map::new();
    m.insert("ref".into(), v.get("ref").cloned().unwrap_or(Value::Null));
    if v.get("ref").is_none() {
        m.shift_remove("ref");
    }
    let tag = match v.get("tagName") {
        Some(t) if truthy(Some(t)) => t.clone(),
        _ => match v.get("tag") {
            Some(t) if truthy(Some(t)) => t.clone(),
            _ => Value::Null,
        },
    };
    m.insert("tagName".into(), tag);
    m.insert(
        "id".into(),
        match v.get("id") {
            Some(t) if truthy(Some(t)) => t.clone(),
            _ => Value::Null,
        },
    );
    m.insert(
        "classes".into(),
        match v.get("classes") {
            Some(c @ Value::Array(_)) => c.clone(),
            _ => json!([]),
        },
    );
    m.insert(
        "textContent".into(),
        truncate_text(v.get("textContent"), MANUAL_APPLY_COMPACT_TEXT_LIMIT),
    );
    Value::Object(m)
}

fn compact_nearby(items: Option<&Value>) -> Value {
    Value::Array(
        arr(items)
            .iter()
            .take(MANUAL_APPLY_COMPACT_NEARBY_LIMIT)
            .map(|item| match item {
                Value::String(_) => {
                    json!({ "text": truncate_text(Some(item), MANUAL_APPLY_COMPACT_TEXT_LIMIT) })
                }
                other => {
                    let mut m = Map::new();
                    if let Some(r) = other.get("ref") {
                        m.insert("ref".into(), r.clone());
                    }
                    if let Some(t) = other.get("tag") {
                        m.insert("tag".into(), t.clone());
                    }
                    m.insert(
                        "classes".into(),
                        match other.get("classes") {
                            Some(c @ Value::Array(_)) => c.clone(),
                            _ => json!([]),
                        },
                    );
                    m.insert(
                        "text".into(),
                        truncate_text(other.get("text"), MANUAL_APPLY_COMPACT_TEXT_LIMIT),
                    );
                    Value::Object(m)
                }
            })
            .collect(),
    )
}

fn compact_op(op: &Value, cwd: &str) -> Value {
    let mut m = Map::new();
    let copy = |m: &mut Map<String, Value>, k: &str| {
        if let Some(v) = op.get(k) {
            m.insert(k.to_string(), v.clone());
        }
    };
    copy(&mut m, "entryId");
    copy(&mut m, "ref");
    copy(&mut m, "contextRef");
    copy(&mut m, "tag");
    copy(&mut m, "elementId");
    m.insert(
        "classes".into(),
        match op.get("classes") {
            Some(c @ Value::Array(_)) => c.clone(),
            _ => json!([]),
        },
    );
    copy(&mut m, "originalText");
    copy(&mut m, "newText");
    if op.get("deleted") == Some(&Value::Bool(true)) {
        m.insert("deleted".into(), json!(true));
    }
    if op.get("removeElement") == Some(&Value::Bool(true)) {
        m.insert("removeElement".into(), json!(true));
    }
    m.insert(
        "sourceHint".into(),
        crate::manual_edits::evidence::sanitize_project_source_hint(op.get("sourceHint"), cwd),
    );
    m.insert("leaf".into(), compact_context(op.get("leaf")));
    m.insert(
        "nearbyEditableTexts".into(),
        compact_nearby(op.get("nearbyEditableTexts")),
    );
    m.insert("container".into(), compact_context(op.get("container")));
    if let Some(Value::Array(h)) = op.get("contextHints") {
        m.insert(
            "contextHints".into(),
            Value::Array(h.iter().take(8).cloned().collect()),
        );
    }
    Value::Object(m)
}

fn compact_entry(entry: &Value, cwd: &str) -> Value {
    let mut m = Map::new();
    if let Some(v) = entry.get("id") {
        m.insert("id".into(), v.clone());
    }
    if let Some(v) = entry.get("pageUrl") {
        m.insert("pageUrl".into(), v.clone());
    }
    m.insert(
        "stagedAt".into(),
        match entry.get("stagedAt") {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => Value::Null,
        },
    );
    m.insert("element".into(), compact_context(entry.get("element")));
    m.insert(
        "ops".into(),
        Value::Array(
            arr(entry.get("ops"))
                .iter()
                .map(|op| compact_op(op, cwd))
                .collect(),
        ),
    );
    Value::Object(m)
}

/// JS: summarizeManualLogFile(file, cwd)
pub fn summarize_manual_log_file(file: Option<&Value>, cwd: &str) -> Option<String> {
    let f = file?.as_str()?;
    if f.is_empty() {
        return None;
    }
    if !jsp::is_absolute(f) {
        return Some(f.to_string());
    }
    let rel = jsp::relative("/", cwd, f);
    if !rel.is_empty() && !rel.starts_with("..") && !jsp::is_absolute(&rel) {
        Some(rel)
    } else {
        Some(f.to_string())
    }
}

fn compact_source_match(m: Option<&Value>, cwd: &str) -> Value {
    let Some(m) = m.filter(|v| v.is_object()) else {
        return Value::Null;
    };
    let file = match m.get("relativeFile") {
        Some(v) if truthy(Some(v)) => Some(v.clone()),
        _ => m.get("file").filter(|v| truthy(Some(v))).cloned(),
    };
    if file.is_none() && !truthy(m.get("line")) {
        return Value::Null;
    }
    let mut out = Map::new();
    if let Some(f) = summarize_manual_log_file(file.as_ref(), cwd) {
        out.insert("file".into(), json!(f));
    }
    out.insert(
        "line".into(),
        match m.get("line") {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => Value::Null,
        },
    );
    out.insert(
        "column".into(),
        match m.get("column") {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => Value::Null,
        },
    );
    let reason = match m.get("reason") {
        Some(v) if truthy(Some(v)) => Some(v.clone()),
        _ => m.get("kind").filter(|v| truthy(Some(v))).cloned(),
    };
    if let Some(r) = reason {
        out.insert("reason".into(), r);
    }
    if let Some(s) = m.get("status").filter(|v| truthy(Some(v))) {
        out.insert("status".into(), s.clone());
    }
    Value::Object(out)
}

fn compact_source_matches(matches: Option<&Value>, limit: usize, cwd: &str) -> Value {
    Value::Array(
        arr(matches)
            .iter()
            .take(limit)
            .map(|m| compact_source_match(Some(m), cwd))
            .filter(|v| !v.is_null())
            .collect(),
    )
}

/// JS: compactManualApplyCandidates(candidates, cwd)
pub fn compact_manual_apply_candidates(candidates: Option<&Value>, cwd: &str) -> Vec<Value> {
    arr(candidates)
        .iter()
        .take(24)
        .map(|c| {
            let mut m = Map::new();
            if let Some(v) = c.get("entryId") {
                m.insert("entryId".into(), v.clone());
            }
            if let Some(v) = c.get("ref") {
                m.insert("ref".into(), v.clone());
            }
            m.insert(
                "sourceHint".into(),
                compact_source_match(c.get("sourceHint"), cwd),
            );
            m.insert(
                "textMatches".into(),
                compact_source_matches(c.get("textMatches"), 8, cwd),
            );
            m.insert(
                "objectKeyMatches".into(),
                compact_source_matches(c.get("objectKeyMatches"), 8, cwd),
            );
            m.insert(
                "contextTextMatches".into(),
                compact_source_matches(c.get("contextTextMatches"), 8, cwd),
            );
            m.insert(
                "locatorMatches".into(),
                compact_source_matches(c.get("locatorMatches"), 6, cwd),
            );
            Value::Object(m)
        })
        .collect()
}

/// JS: compactManualApplyBatch(batch, cwd)
pub fn compact_manual_apply_batch(batch: &Value, cwd: &str) -> Value {
    let entries: Vec<Value> = entries_of(batch)
        .iter()
        .map(|entry| compact_entry(entry, cwd))
        .collect();
    let candidates = compact_manual_apply_candidates(batch.get("candidates"), cwd);
    let mut m = Map::new();
    if let Some(v) = batch.get("version") {
        m.insert("version".into(), v.clone());
    }
    m.insert(
        "pageUrl".into(),
        match batch.get("pageUrl") {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => Value::Null,
        },
    );
    if let Some(v) = batch.get("count") {
        m.insert("count".into(), v.clone());
    }
    m.insert("entries".into(), Value::Array(entries.clone()));
    let mut ops: Vec<Value> = Vec::new();
    for entry in &entries {
        let id = entry.get("id").cloned().unwrap_or(Value::Null);
        for op in arr(entry.get("ops")) {
            // JS: compactManualApplyOp creates `entryId` as the first key
            // (undefined when absent), so `{ ...op, entryId }` keeps it first.
            let mut o = Map::new();
            o.insert("entryId".into(), id.clone());
            for (k, v) in op.as_object().cloned().unwrap_or_default() {
                if k != "entryId" {
                    o.insert(k, v);
                }
            }
            ops.push(Value::Object(o));
        }
    }
    m.insert("ops".into(), Value::Array(ops));
    if !candidates.is_empty() {
        m.insert("candidates".into(), Value::Array(candidates));
    }
    if let Some(ctx) = batch.get("context").filter(|v| truthy(Some(v))) {
        let mut c = Map::new();
        for k in [
            "bufferPath",
            "totalEntries",
            "totalOps",
            "chunkIndex",
            "chunkTotal",
            "totalApplyOps",
        ] {
            if let Some(v) = ctx.get(k) {
                c.insert(k.to_string(), v.clone());
            }
        }
        m.insert("context".into(), Value::Object(c));
    }
    Value::Object(m)
}

/// JS: manualApplyReplyCommand / buildManualApplyAgentAction
pub fn build_manual_apply_agent_action(id: Option<&str>) -> Value {
    let id = id.filter(|s| !s.is_empty()).unwrap_or("EVENT_ID");
    json!({
        "kind": "manual_edit_apply",
        "required": "apply_source_edits_then_reply",
        "replyCommand": format!("live-poll.mjs --reply {} done --data '<json>'", id),
        "warning": "Polling only leases this work item; it does not commit source edits.",
    })
}

fn normalize_project_file(file: Option<&Value>, cwd: &str) -> Option<String> {
    let f = file?.as_str()?;
    if f.is_empty() {
        return None;
    }
    let abs = if jsp::is_absolute(f) {
        f.to_string()
    } else {
        jsp::resolve(cwd, &[f])
    };
    let rel = jsp::relative("/", cwd, &abs);
    if rel.is_empty() || rel.starts_with("..") || jsp::is_absolute(&rel) {
        return None;
    }
    // impeccable#103: with its links followed too. The rollback writes these files, and a checkout can commit the
    // transaction that names them and holds what to write.
    crate::source_search::may_name(f, cwd).then_some(rel)
}

/// JS: collectManualApplyFiles(batch, extraFiles, cwd)
pub fn collect_manual_apply_files(batch: &Value, extra_files: &[Value], cwd: &str) -> Vec<String> {
    let mut files: Vec<Value> = Vec::new();
    for entry in entries_of(batch) {
        for op in arr(entry.get("ops")) {
            files.push(
                op.get("sourceHint")
                    .and_then(|h| h.get("file"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
        }
    }
    for c in arr(batch.get("candidates")) {
        files.push(
            c.get("sourceHint")
                .and_then(|h| h.get("relativeFile"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        files.push(
            c.get("sourceHint")
                .and_then(|h| h.get("file"))
                .cloned()
                .unwrap_or(Value::Null),
        );
        for k in [
            "textMatches",
            "objectKeyMatches",
            "locatorMatches",
            "contextTextMatches",
        ] {
            for item in arr(c.get(k)) {
                files.push(item.get("file").cloned().unwrap_or(Value::Null));
            }
        }
    }
    files.extend(extra_files.iter().cloned());
    // [...new Set(files)] dedupes by SameValueZero on the raw values.
    let mut seen: Vec<Value> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for f in files {
        if seen.contains(&f) {
            continue;
        }
        seen.push(f.clone());
        // One file can be named in two ways: from the project on, and by its whole path (impeccable#151).
        if let Some(rel) = normalize_project_file(Some(&f), cwd).filter(|rel| !out.contains(rel)) {
            out.push(rel);
        }
    }
    out
}

/// JS: summarizeManualApplyEvent(event, batch, cwd)
pub fn summarize_manual_apply_event(event: &Map<String, Value>, batch: &Value, cwd: &str) -> Value {
    let entries = entries_of(batch);
    let op_count: usize = entries.iter().map(|e| arr(e.get("ops")).len()).sum();
    json!({
        "pageUrl": match event.get("pageUrl") { Some(v) if truthy(Some(v)) => v.clone(), _ => Value::Null },
        "chunk": match event.get("chunk") { Some(v) if truthy(Some(v)) => v.clone(), _ => Value::Null },
        "entryCount": entries.len(),
        "opCount": op_count,
        "files": collect_manual_apply_files(batch, &[], cwd),
    })
}

/// JS: compactManualLogText(value, max)
pub fn compact_manual_log_text(value: Option<&Value>, max: usize) -> Option<String> {
    let s = value?.as_str()?;
    let normalized: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let len = normalized.encode_utf16().count();
    if len <= max {
        return Some(normalized);
    }
    let u: Vec<u16> = normalized.encode_utf16().take(max).collect();
    Some(format!(
        "{}... [truncated {} chars]",
        String::from_utf16_lossy(&u),
        len - max
    ))
}

fn opt_insert(m: &mut Map<String, Value>, k: &str, v: Option<Value>) {
    if let Some(v) = v {
        m.insert(k.to_string(), v);
    }
}

/// JS: summarizeManualDiagnostics(items, cwd) -> undefined | array
pub fn summarize_manual_diagnostics(items: Option<&Value>, cwd: &str) -> Option<Value> {
    let items = arr(items);
    if items.is_empty() {
        return None;
    }
    Some(Value::Array(
        items
            .iter()
            .take(12)
            .map(|item| {
                let mut m = Map::new();
                let reason = match item.get("reason") {
                    Some(v) if truthy(Some(v)) => Some(v.clone()),
                    _ => item.get("kind").filter(|v| truthy(Some(v))).cloned(),
                };
                opt_insert(&mut m, "reason", reason);
                opt_insert(
                    &mut m,
                    "detail",
                    compact_manual_log_text(item.get("detail"), 220).map(Value::String),
                );
                opt_insert(
                    &mut m,
                    "message",
                    compact_manual_log_text(item.get("message"), 300).map(Value::String),
                );
                let file = match item.get("file") {
                    Some(v) if truthy(Some(v)) => Some(v.clone()),
                    _ => item
                        .get("relativeFile")
                        .filter(|v| truthy(Some(v)))
                        .cloned(),
                };
                opt_insert(
                    &mut m,
                    "file",
                    summarize_manual_log_file(file.as_ref(), cwd).map(Value::String),
                );
                opt_insert(
                    &mut m,
                    "line",
                    item.get("line").filter(|v| truthy(Some(v))).cloned(),
                );
                opt_insert(
                    &mut m,
                    "ref",
                    compact_manual_log_text(item.get("ref"), 180).map(Value::String),
                );
                opt_insert(
                    &mut m,
                    "marker",
                    compact_manual_log_text(item.get("marker"), 120).map(Value::String),
                );
                if let Some(Value::Array(files)) = item.get("files") {
                    m.insert(
                        "files".into(),
                        Value::Array(
                            files
                                .iter()
                                .take(8)
                                .filter_map(|f| summarize_manual_log_file(Some(f), cwd))
                                .map(Value::String)
                                .collect(),
                        ),
                    );
                }
                Value::Object(m)
            })
            .collect(),
    ))
}

/// JS: summarizeManualApplyFailures(failed, cwd)
pub fn summarize_manual_apply_failures(failed: Option<&Value>, cwd: &str) -> Value {
    let Some(Value::Array(failed)) = failed else {
        return json!([]);
    };
    Value::Array(
        failed
            .iter()
            .take(20)
            .map(|item| {
                let mut m = Map::new();
                let id = match item.get("id") {
                    Some(v) if truthy(Some(v)) => v.clone(),
                    _ => match item.get("entryId") {
                        Some(v) if truthy(Some(v)) => v.clone(),
                        _ => Value::Null,
                    },
                };
                m.insert("id".into(), id);
                let reason = match item.get("reason") {
                    Some(v) if truthy(Some(v)) => v.clone(),
                    _ => match item.get("message") {
                        Some(v) if truthy(Some(v)) => v.clone(),
                        _ => json!("failed"),
                    },
                };
                m.insert("reason".into(), reason);
                opt_insert(
                    &mut m,
                    "message",
                    compact_manual_log_text(item.get("message"), 300).map(Value::String),
                );
                if let Some(Value::Array(files)) = item.get("files") {
                    m.insert(
                        "files".into(),
                        Value::Array(
                            files
                                .iter()
                                .take(12)
                                .filter_map(|f| summarize_manual_log_file(Some(f), cwd))
                                .map(Value::String)
                                .collect(),
                        ),
                    );
                }
                opt_insert(
                    &mut m,
                    "checks",
                    summarize_manual_diagnostics(item.get("checks"), cwd),
                );
                opt_insert(
                    &mut m,
                    "failures",
                    summarize_manual_diagnostics(item.get("failures"), cwd),
                );
                opt_insert(
                    &mut m,
                    "candidates",
                    summarize_manual_diagnostics(item.get("candidates"), cwd),
                );
                Value::Object(m)
            })
            .collect(),
    )
}

fn manual_apply_result_shape_hint(event_id: &str) -> String {
    format!(
        "Use live-poll.mjs --reply {} done --data '{{\"status\":\"done\",\"appliedEntryIds\":[\"ENTRY_ID\"],\"failed\":[],\"files\":[\"src/page.html\"],\"notes\":[]}}'",
        event_id
    )
}

fn invalid_result(reason: &str, event_id: &str, extra: &[(&str, Value)]) -> Result<Value, Value> {
    let mut body = Map::new();
    body.insert("error".into(), json!("invalid_manual_apply_result"));
    body.insert("reason".into(), json!(reason));
    body.insert(
        "hint".into(),
        json!(manual_apply_result_shape_hint(event_id)),
    );
    for (k, v) in extra {
        body.insert((*k).to_string(), v.clone());
    }
    Err(Value::Object(body))
}

/// JS: validateManualApplyResultMessage(msg, deferred). Ok(result) or
/// Err(400 body).
pub fn validate_manual_apply_result_message(
    msg: &Map<String, Value>,
    deferred_batch: &Value,
    deferred_event_id: Option<&str>,
) -> Result<Value, Value> {
    let event_id: String = match msg.get("id") {
        Some(v) if truthy(Some(v)) => match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        },
        _ => deferred_event_id
            .filter(|s| !s.is_empty())
            .unwrap_or("EVENT_ID")
            .to_string(),
    };
    let data = match msg.get("data") {
        Some(Value::Object(d)) => d,
        _ => return invalid_result("missing_result_data", &event_id, &[]),
    };
    if data.contains_key("entries") || data.contains_key("ops") {
        return invalid_result("summary_result_not_allowed", &event_id, &[]);
    }
    let status = data.get("status").and_then(|s| s.as_str()).unwrap_or("");
    if !matches!(status, "done" | "partial" | "error") {
        return invalid_result(
            "invalid_status",
            &event_id,
            &[("status", data.get("status").cloned().unwrap_or(Value::Null))],
        );
    }
    for key in ["appliedEntryIds", "failed", "files", "notes"] {
        if !matches!(data.get(key), Some(Value::Array(_))) {
            return invalid_result(&format!("{}_must_be_array", key), &event_id, &[]);
        }
    }
    let applied = arr(data.get("appliedEntryIds"));
    let files = arr(data.get("files"));
    let notes = arr(data.get("notes"));
    let failed = arr(data.get("failed"));
    for (index, v) in applied.iter().enumerate() {
        if !matches!(v, Value::String(s) if !s.is_empty()) {
            return invalid_result(
                "appliedEntryIds_must_contain_strings",
                &event_id,
                &[("index", json!(index))],
            );
        }
    }
    for (index, v) in files.iter().enumerate() {
        if !matches!(v, Value::String(s) if !s.is_empty()) {
            return invalid_result(
                "files_must_contain_strings",
                &event_id,
                &[("index", json!(index))],
            );
        }
    }
    for (index, v) in notes.iter().enumerate() {
        if !v.is_string() {
            return invalid_result(
                "notes_must_contain_strings",
                &event_id,
                &[("index", json!(index))],
            );
        }
    }
    for (index, item) in failed.iter().enumerate() {
        if !item.is_object() {
            return invalid_result(
                "failed_must_contain_objects",
                &event_id,
                &[("index", json!(index))],
            );
        }
        if !matches!(item.get("entryId"), Some(Value::String(s)) if !s.is_empty()) {
            return invalid_result(
                "failed_entryId_required",
                &event_id,
                &[("index", json!(index))],
            );
        }
        if !matches!(item.get("reason"), Some(Value::String(s)) if !s.is_empty()) {
            return invalid_result(
                "failed_reason_required",
                &event_id,
                &[("index", json!(index))],
            );
        }
    }
    let event_entry_ids: Vec<Value> = entries_of(deferred_batch)
        .iter()
        .filter_map(|e| e.get("id"))
        .filter(|v| truthy(Some(v)))
        .cloned()
        .collect();
    for id in applied {
        if !event_entry_ids.is_empty() && !event_entry_ids.contains(id) {
            return invalid_result(
                "applied_entry_id_not_in_event",
                &event_id,
                &[("entryId", id.clone())],
            );
        }
    }
    for item in failed {
        let eid = item.get("entryId").cloned().unwrap_or(Value::Null);
        if !event_entry_ids.is_empty() && !event_entry_ids.contains(&eid) {
            return invalid_result(
                "failed_entry_id_not_in_event",
                &event_id,
                &[("entryId", eid)],
            );
        }
    }
    if status == "done" {
        if !failed.is_empty() {
            return invalid_result("done_result_has_failed_entries", &event_id, &[]);
        }
        if count_manual_apply_ops(deferred_batch) > 0 && applied.is_empty() {
            return invalid_result("done_result_missing_applied_entry_ids", &event_id, &[]);
        }
    }
    if status == "partial" && applied.is_empty() && failed.is_empty() {
        return invalid_result("partial_result_has_no_entries", &event_id, &[]);
    }
    if status == "error" && !applied.is_empty() {
        return invalid_result("error_result_has_applied_entries", &event_id, &[]);
    }
    let mut result = Map::new();
    result.insert("status".into(), json!(status));
    if let Some(Value::String(m)) = data.get("message") {
        result.insert("message".into(), json!(m));
    }
    result.insert("appliedEntryIds".into(), Value::Array(applied.to_vec()));
    result.insert("failed".into(), Value::Array(failed.to_vec()));
    result.insert("files".into(), Value::Array(files.to_vec()));
    result.insert("notes".into(), Value::Array(notes.to_vec()));
    Ok(Value::Object(result))
}

/// JS: normalizeApplyChunkResult(result)
fn normalize_apply_chunk_result(result: &Value) -> Value {
    let status = match result.get("status").and_then(|s| s.as_str()) {
        Some("partial") => "partial",
        Some("error") => "error",
        _ => "done",
    };
    json!({
        "status": status,
        "message": match result.get("message") { Some(Value::String(s)) => json!(s), _ => Value::Null },
        "appliedEntryIds": arr(result.get("appliedEntryIds")).iter().filter(|v| v.is_string()).cloned().collect::<Vec<_>>(),
        "failed": arr(result.get("failed")).iter().filter(|v| truthy(Some(v))).cloned().collect::<Vec<_>>(),
        "files": arr(result.get("files")).iter().filter(|v| v.is_string()).cloned().collect::<Vec<_>>(),
        "notes": arr(result.get("notes")).iter().filter(|v| v.is_string()).cloned().collect::<Vec<_>>(),
    })
}

fn first_failure_reason(result: &Value) -> Option<Value> {
    let first = arr(result.get("failed")).iter().find(|v| truthy(Some(v)))?;
    match first.get("reason") {
        Some(v) if truthy(Some(v)) => Some(v.clone()),
        _ => first.get("message").filter(|v| truthy(Some(v))).cloned(),
    }
}

/// One chunk of a split batch.
pub struct ApplyChunk {
    pub batch: Value,
    pub meta: Option<Value>,
    pub entry_ids: Vec<Value>,
    pub op_counts_by_entry: Vec<(Value, usize)>,
}

struct ChunkBuilder {
    entries: Vec<Value>,
    entry_index: Vec<(Value, usize)>,
    ops: Vec<Value>,
    refs_by_entry: Vec<(Value, Vec<Value>)>,
    op_counts_by_entry: Vec<(Value, usize)>,
    op_count: usize,
}

impl ChunkBuilder {
    fn new() -> ChunkBuilder {
        ChunkBuilder {
            entries: vec![],
            entry_index: vec![],
            ops: vec![],
            refs_by_entry: vec![],
            op_counts_by_entry: vec![],
            op_count: 0,
        }
    }
    fn add_op(&mut self, entry: &Value, op: &Value) {
        let id = entry.get("id").cloned().unwrap_or(Value::Null);
        let idx = match self.entry_index.iter().find(|(k, _)| *k == id) {
            Some((_, i)) => *i,
            None => {
                let mut e = entry.as_object().cloned().unwrap_or_default();
                e.insert("ops".into(), json!([]));
                self.entries.push(Value::Object(e));
                let i = self.entries.len() - 1;
                self.entry_index.push((id.clone(), i));
                i
            }
        };
        if let Some(Value::Array(ops)) = self.entries[idx].get_mut("ops") {
            ops.push(op.clone());
        }
        let mut o = op.as_object().cloned().unwrap_or_default();
        let entry_id = match op.get("entryId") {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => id.clone(),
        };
        o.insert("entryId".into(), entry_id);
        self.ops.push(Value::Object(o));
        if !self.refs_by_entry.iter().any(|(k, _)| *k == id) {
            self.refs_by_entry.push((id.clone(), vec![]));
        }
        if let Some(r) = op.get("ref").filter(|v| truthy(Some(v))) {
            if let Some((_, refs)) = self.refs_by_entry.iter_mut().find(|(k, _)| *k == id) {
                if !refs.contains(r) {
                    refs.push(r.clone());
                }
            }
        }
        match self.op_counts_by_entry.iter_mut().find(|(k, _)| *k == id) {
            Some((_, n)) => *n += 1,
            None => self.op_counts_by_entry.push((id.clone(), 1)),
        }
        self.op_count += 1;
    }
}

fn filter_chunk_candidates(batch: &Value, refs_by_entry: &[(Value, Vec<Value>)]) -> Vec<Value> {
    arr(batch.get("candidates"))
        .iter()
        .filter(|c| {
            let eid = c.get("entryId").cloned().unwrap_or(Value::Null);
            let Some((_, refs)) = refs_by_entry.iter().find(|(k, _)| *k == eid) else {
                return false;
            };
            match c.get("ref") {
                Some(r) if truthy(Some(r)) => refs.contains(r),
                _ => true,
            }
        })
        .cloned()
        .collect()
}

/// JS: splitManualApplyBatch(batch, maxOps)
pub fn split_manual_apply_batch(batch: &Value, max_ops: usize) -> Vec<ApplyChunk> {
    let total = count_manual_apply_ops(batch);
    let entry_ids = |entries: &[Value]| -> Vec<Value> {
        entries
            .iter()
            .filter_map(|e| e.get("id"))
            .filter(|v| truthy(Some(v)))
            .cloned()
            .collect()
    };
    if total <= max_ops {
        return vec![ApplyChunk {
            batch: batch.clone(),
            meta: None,
            entry_ids: entry_ids(entries_of(batch)),
            op_counts_by_entry: entries_of(batch)
                .iter()
                .map(|e| {
                    (
                        e.get("id").cloned().unwrap_or(Value::Null),
                        arr(e.get("ops")).len(),
                    )
                })
                .collect(),
        }];
    }
    let mut raw: Vec<ChunkBuilder> = Vec::new();
    let mut current = ChunkBuilder::new();
    for entry in entries_of(batch) {
        let ops = arr(entry.get("ops"));
        if ops.len() <= max_ops {
            if current.op_count > 0 && current.op_count + ops.len() > max_ops {
                raw.push(std::mem::replace(&mut current, ChunkBuilder::new()));
            }
            for op in ops {
                current.add_op(entry, op);
            }
            continue;
        }
        if current.op_count > 0 {
            raw.push(std::mem::replace(&mut current, ChunkBuilder::new()));
        }
        for op in ops {
            if current.op_count >= max_ops {
                raw.push(std::mem::replace(&mut current, ChunkBuilder::new()));
            }
            current.add_op(entry, op);
        }
    }
    if current.op_count > 0 {
        raw.push(current);
    }
    let n = raw.len();
    raw.into_iter()
        .enumerate()
        .map(|(index, chunk)| {
            let mut b = batch.as_object().cloned().unwrap_or_default();
            b.insert("count".into(), json!(chunk.op_count));
            b.insert("entries".into(), Value::Array(chunk.entries.clone()));
            b.insert("ops".into(), Value::Array(chunk.ops.clone()));
            b.insert(
                "candidates".into(),
                Value::Array(filter_chunk_candidates(batch, &chunk.refs_by_entry)),
            );
            let mut ctx = batch
                .get("context")
                .and_then(|c| c.as_object())
                .cloned()
                .unwrap_or_default();
            ctx.insert("totalEntries".into(), json!(chunk.entries.len()));
            ctx.insert("totalOps".into(), json!(chunk.op_count));
            ctx.insert("chunkIndex".into(), json!(index + 1));
            ctx.insert("chunkTotal".into(), json!(n));
            ctx.insert("totalApplyOps".into(), json!(total));
            b.insert("context".into(), Value::Object(ctx));
            ApplyChunk {
                batch: Value::Object(b),
                meta: Some(json!({
                    "index": index + 1,
                    "total": n,
                    "opCount": chunk.op_count,
                    "totalOpCount": total,
                })),
                entry_ids: entry_ids(&chunk.entries),
                op_counts_by_entry: chunk.op_counts_by_entry,
            }
        })
        .collect()
}

const NOT_READ: &str = "could not be read before the apply";

/// JS: snapshotApplyEventFiles(batch, cwd)
pub fn snapshot_apply_event_files(batch: &Value, cwd: &str) -> Vec<(String, FileSnapshot)> {
    let mut out = Vec::new();
    for rel in collect_manual_apply_files(batch, &[], cwd) {
        let abs = jsp::resolve(cwd, &[&rel]);
        let (exists, content) = super::before_an_apply(&abs);
        out.push((rel, FileSnapshot { exists, content }));
    }
    out
}

/// JS: rollbackApplySnapshot(batch, rollbackSnapshot, extraFiles, reason, cwd). For a late answer `late` has the edits of its apply:
/// the user can have written in the files since, and that stays (impeccable#132), or is kept (impeccable#151). `of` is its transaction.
pub fn rollback_apply_snapshot(
    batch: &Value,
    snapshot: &[(String, FileSnapshot)],
    extra_files: &[Value],
    cwd: &str,
    env: &Env,
    late: Option<(&[Value], &Value)>,
) -> Value {
    let scope = collect_manual_apply_files(batch, extra_files, cwd);
    let mut rolled: Vec<String> = Vec::new();
    let left = |f: &&Value| f.as_str().is_some_and(|s| !s.is_empty()) && normalize_project_file(Some(*f), cwd).is_none();
    let mut failures: Vec<Value> =
        extra_files.iter().filter(left).map(|f| json!({ "file": f, "reason": "outside_project" })).collect();
    let of_scope = snapshot.iter().filter(|(rel, _)| scope.contains(rel)).map(|(rel, before)| {
        let mut item = json!({ "file": rel, "exists": before.exists });
        item.as_object_mut().unwrap().extend(before.content.as_deref().map(super::content_to_keep).into_iter().flatten());
        item
    });
    let without = late.map(|(ops, of)| without_the_edits(&of_scope.collect::<Vec<_>>(), ops, of, cwd, env)).unwrap_or_default();
    for rel in scope {
        if without.is_left_alone(&rel) {
            continue;
        }
        let Some((_, before)) = snapshot.iter().find(|(k, _)| *k == rel) else {
            // Only the answer names it: nobody knows what it was.
            failures.push(json!({ "file": rel, "reason": "no_snapshot" }));
            continue;
        };
        let abs = jsp::resolve(cwd, &[&rel]);
        let res: Result<(), String> = (|| {
            if before.exists {
                let content = before.content.as_ref().ok_or(NOT_READ)?;
                let of_edits = without.texts.iter().find(|(file, ..)| *file == rel);
                let text = of_edits.map_or(Some(content), |(_, text, _)| text.as_ref());
                text.map_or(Ok(()), |text| crate::util::write_back(&abs, text)).map_err(|e| e.to_string())?;
                if of_edits.is_some_and(|(_, _, others)| *others) {
                    failures.push(json!({ "file": rel, "reason": "changed_since" }));
                }
            } else if exists(&abs) {
                std::fs::remove_file(&abs).map_err(|e| e.to_string())?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => rolled.push(rel),
            Err(e) => {
                failures.push(json!({ "file": rel, "reason": "restore_failed", "message": e }))
            }
        }
    }
    failures.extend(without.not_kept);
    let mut result = json!({ "rolledBackFiles": rolled, "rollbackFailures": failures });
    if let Some((place, files)) = without.kept {
        result["beforeRollbackIn"] = json!(place);
        result["changedFiles"] = json!(files);
    }
    result
}

/// JS: manualApplyTransactionPath(cwd)
pub fn manual_apply_transaction_path(cwd: &str, env: &Env) -> String {
    jsp::join(&[&live_dir(cwd, env), "manual-edit-apply-transaction.json"])
}

const TRANSACTION_MAC: &str = "mac";
/// As it is named to the user.
pub const TRANSACTION_FILE: &str = ".impeccable/live/manual-edit-apply-transaction.json";

fn transaction_signer(cwd: &str, env: &Env, create: bool) -> crate::journal_key::Signer {
    crate::journal_key::Signer::new(&jsp::dirname(&crate::paths::impeccable_dir(cwd, env)), env, create)
}

/// JS: readManualApplyTransaction(cwd). Only one that this machine wrote for this project (impeccable#103): the rollback at
/// server start writes what is in it over the files it names, and a checkout can commit one.
pub fn read_manual_apply_transaction(cwd: &str, env: &Env) -> Option<Value> {
    let file = manual_apply_transaction_path(cwd, env);
    if !live_folder_is_real("", cwd, env) {
        return None;
    }
    let mut transaction = read_json(&file)?;
    let mac = transaction.as_object_mut()?.shift_remove(TRANSACTION_MAC)?;
    transaction_signer(cwd, env, false).verify("transaction", "", &transaction.to_string(), mac.as_str()?)?;
    Some(transaction)
}

/// Whether something is there that `read_manual_apply_transaction` does not read: of a checkout, or of an older version, and
/// then maybe the only copy of the user's text from before an apply that was cut short.
pub fn unread_manual_apply_transaction(cwd: &str, env: &Env) -> bool {
    std::fs::symlink_metadata(manual_apply_transaction_path(cwd, env)).is_ok()
        && read_manual_apply_transaction(cwd, env).is_none()
}

/// Out of the way of the next one, not deleted. Returns where it is now.
fn set_transaction_aside(cwd: &str, env: &Env) -> Result<String, String> {
    if !live_folder_is_real("cache", cwd, env) {
        return Err(".impeccable/live/cache is a link or not a folder".to_string());
    }
    let dir = jsp::join(&[&live_dir(cwd, env), "cache"]);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let name = format!("manual-edit-apply-transaction.{}.json", random_id8());
    std::fs::rename(manual_apply_transaction_path(cwd, env), jsp::join(&[&dir, &name])).map_err(|e| e.to_string())?;
    Ok(format!(".impeccable/live/cache/{name}"))
}

/// The transaction, out of the way if that can be, as it may be all that is left of what was not written back. Returns where it
/// is, or None if there is no transaction with that id. An apply of another page may have moved it before.
pub fn keep_manual_apply_transaction(cwd: &str, env: &Env, transaction_id: Option<&str>) -> Option<String> {
    let is_it = |there: &Value| transaction_id.is_none_or(|id| there.get("id").and_then(Value::as_str) == Some(id));
    if !read_manual_apply_transaction(cwd, env).is_some_and(|there| is_it(&there)) {
        let at = |name: &String| jsp::join(&[&live_dir(cwd, env), "cache", &jsp::basename(name)]);
        let moved = kept_manual_apply_transactions(cwd, env).into_iter().filter(|name| name != TRANSACTION_FILE);
        return transaction_id.and_then(|_| moved.into_iter().find(|name| read_json(&at(name)).is_some_and(|there| is_it(&there))));
    }
    Some(set_transaction_aside(cwd, env).unwrap_or_else(|_| TRANSACTION_FILE.to_string()))
}

const BEFORE_ROLLBACK: &str = "before-rollback.";

/// The files that a rollback is about to change.
#[derive(Default)]
struct AboutToChange {
    /// Each with what is in it now, and that is not what was in it before the apply.
    keep: Vec<(String, Vec<u8>)>,
    /// Made since, and not readable: to delete it would need no more than its folder.
    unread: Vec<(String, String)>,
    /// Deleted since: written again.
    gone: Vec<String>,
}

fn about_to_change(files: &[Value], cwd: &str) -> AboutToChange {
    let mut found = AboutToChange::default();
    for item in files {
        let Some(rel) = normalize_project_file(item.get("file"), cwd) else { continue };
        let was_there = truthy(item.get("exists"));
        let before = super::content_to_restore(item);
        match std::fs::read(jsp::resolve(cwd, &[&rel])) {
            // One that was not there is deleted; one whose old text is not known is left alone.
            Ok(now) if !was_there || before.as_ref().is_some_and(|before| *before != now) => found.keep.push((rel, now)),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => found.gone.extend((was_there && before.is_some()).then_some(rel)),
            // To write over one that was there reads it first, and fails.
            Err(e) => found.unread.extend((!was_there).then(|| (rel, e.to_string()))),
        }
    }
    found
}

/// Of what a rollback is about to write over, what is not the old text with edits in it: half of an apply, an edit that the agent wrote
/// in its own way, or what the user or an apply of another page wrote in the same file since (impeccable#151). A file that was not
/// there before is that too. `late::without_the_edits` does not say it: what the user wrote on the line of an edit counts as the edit there.
fn not_of_the_edits(changing: Vec<(String, Vec<u8>)>, files: &[Value], ops: &[Value], cwd: &str) -> Vec<(String, Vec<u8>)> {
    let before = |rel: &String| {
        let item = files.iter().find(|item| normalize_project_file(item.get("file"), cwd).as_ref() == Some(rel))?;
        truthy(item.get("exists")).then(|| super::content_to_restore(item))?
    };
    changing.into_iter().filter(|(rel, now)| !before(rel).is_some_and(|before| is_only_edited(ops, rel, &before, now, cwd))).collect()
}

/// Whether the hint of an edit is of this file. It is as the page gave it: Astro names a file by its whole path, or by that from the root
/// of the project on.
fn names_the_file(hint: &str, file: &str, cwd: &str) -> bool {
    let of_the_root = || hint.strip_prefix('/').is_some_and(|hint| hint == file.replace('\\', "/"));
    hint.trim_start_matches("./") == file || of_the_root() || normalize_project_file(Some(&json!(hint)), cwd).as_deref() == Some(file)
}

/// Whether `now` is `before` with some of the edits of that file in its lines, and nothing else. A short text is an edit only on the
/// line that the edit is said to be on: a `3` that became a `4` somewhere else can be the user's.
fn is_only_edited(ops: &[Value], file: &str, before: &[u8], now: &[u8], cwd: &str) -> bool {
    let text = |op: &Value, name: &str| op.get(name).and_then(Value::as_str).unwrap_or_default().to_string();
    let of_file = |op: &&Value| op["sourceHint"]["file"].as_str().is_none_or(|hint| hint.is_empty() || names_the_file(hint, file, cwd));
    let edits: Vec<(String, String, Option<usize>)> =
        ops.iter().filter(of_file).map(|op| (text(op, "originalText"), text(op, "newText"), super::late::hinted_line(op))).filter(|(from, ..)| !from.is_empty()).collect();
    let is_edited = |at: usize, old: &[u8], new: &[u8]| {
        if old == new {
            return true;
        }
        let (Ok(old), Ok(new)) = (std::str::from_utf8(old), std::str::from_utf8(new)) else { return false };
        let mut line = old.to_string();
        let mut here = edits.iter().filter(|(from, _, hint)| super::late::is_long_enough(from) || *hint == Some(at));
        here.any(|(from, to, _)| {
            let alone = old.replacen(from, to, 1);
            line = line.replacen(from, to, 1);
            alone == new || line == new
        })
    };
    let lines = |text: &[u8]| text.iter().filter(|b| **b == b'\n').count();
    lines(before) == lines(now) && before.split(|b| *b == b'\n').zip(now.split(|b| *b == b'\n')).enumerate().all(|(at, (old, new))| is_edited(at, old, new))
}

/// Files with the edits taken out of them line by line, and not written back whole.
#[derive(Default)]
struct Without {
    /// Each file that is not as it was: its text without the edits, or None if that is what is there, and whether other changes are left in it.
    texts: Vec<(String, Option<Vec<u8>>, bool)>,
    /// Where what goes with the edits is kept, and of which files.
    kept: Option<(String, Vec<String>)>,
    /// The files whose text cannot be kept. They are not to be written over.
    not_kept: Vec<Value>,
}

impl Without {
    fn is_left_alone(&self, rel: &str) -> bool {
        self.not_kept.iter().any(|failure| failure["file"] == rel)
    }
}

/// `files` without the edits. What the user wrote on the line of an edit goes with the edit, and so does a file that was not there
/// before: that is kept first (impeccable#151). `of` is the transaction.
fn without_the_edits(files: &[Value], ops: &[Value], of: &Value, cwd: &str, env: &Env) -> Without {
    let about = about_to_change(files, cwd);
    let (mut texts, mut keep) = (Vec::new(), Vec::new());
    for (rel, now) in about.keep {
        let item = files.iter().find(|item| normalize_project_file(item.get("file"), cwd).as_ref() == Some(&rel));
        if let Some(before) = item.filter(|item| truthy(item.get("exists"))).and_then(super::content_to_restore) {
            // `late` knows a file by its name in the project alone (impeccable#151).
            let mut named = ops.to_vec();
            for op in named.iter_mut().filter(|op| op["sourceHint"]["file"].as_str().is_some_and(|hint| names_the_file(hint, &rel, cwd))) {
                op["sourceHint"]["file"] = json!(rel);
            }
            let (text, others) = super::late::without_the_edits(&named, &rel, &before, &now);
            let is_as_now = text == now;
            let loses_nothing = is_only_edited(ops, &rel, &text, &now, cwd);
            texts.push((rel.clone(), (!is_as_now).then_some(text), others));
            if loses_nothing {
                continue;
            }
        }
        keep.push((rel, now));
    }
    let mut not_kept: Vec<Value> = about.unread.iter().map(|(rel, e)| present_text_not_kept(rel, e)).collect();
    let kept = keep_or_say(&keep, of, cwd, env, &mut not_kept);
    Without { texts, kept, not_kept }
}

/// Keeps what is in these files. Where that fails, they are among `not_kept`.
fn keep_or_say(keep: &[(String, Vec<u8>)], of: &Value, cwd: &str, env: &Env, not_kept: &mut Vec<Value>) -> Option<(String, Vec<String>)> {
    if keep.is_empty() {
        return None;
    }
    let names = keep.iter().map(|(rel, _)| rel.clone());
    match keep_before_rollback(keep, of, cwd, env) {
        Ok(place) => Some((place, names.collect())),
        Err(e) => {
            not_kept.extend(names.map(|rel| present_text_not_kept(&rel, &e)));
            None
        }
    }
}

/// Before `files` are written back whole: keeps what else is in them. Returns where and of which, and those whose text cannot be kept
/// and why: these are not to be written over.
#[allow(clippy::type_complexity)]
pub fn keep_what_is_not_of_the_edits(files: &[Value], ops: &[Value], transaction: &Value, cwd: &str, env: &Env) -> (Option<(String, Vec<String>)>, Vec<Value>) {
    let about = about_to_change(files, cwd);
    let mut not_kept: Vec<Value> = about.unread.iter().map(|(rel, e)| present_text_not_kept(rel, e)).collect();
    let kept = keep_or_say(&not_of_the_edits(about.keep, files, ops, cwd), transaction, cwd, env, &mut not_kept);
    (kept, not_kept)
}

fn present_text_not_kept(rel: &str, why: &str) -> Value {
    json!({ "file": rel, "reason": "present_text_not_kept", "message": why })
}

/// Where what a rollback wrote over is kept, and of which files.
pub const KEPT_KEYS: [&str; 2] = ["beforeRollbackIn", "changedFiles"];

/// What the log says of it.
pub fn kept_line(undone: &Value) -> Option<String> {
    let place = undone["beforeRollbackIn"].as_str()?;
    let files = undone["changedFiles"].as_array()?.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ");
    let files = crate::instructions::one_line(&files);
    Some(format!("[impeccable] before an apply of copy edits was to be undone, what was in {files} was kept in {place}: it can be more than the edits, half of the apply or a change of yours.\n"))
}

/// Keeps what is in these files now, in one file beside the transactions that are kept. Returns where.
fn keep_before_rollback(changing: &[(String, Vec<u8>)], transaction: &Value, cwd: &str, env: &Env) -> Result<String, String> {
    if !live_folder_is_real("cache", cwd, env) {
        return Err(".impeccable/live/cache is a link or not a folder".to_string());
    }
    let files: Vec<Value> = changing
        .iter()
        .map(|(rel, now)| {
            let mut entry = json!({ "file": rel, "exists": true });
            entry.as_object_mut().unwrap().extend(super::content_to_keep(now));
            entry
        })
        .collect();
    let kept = json!({ "version": 1, "transaction": transaction, "createdAt": iso_now(), "files": files });
    let dir = jsp::join(&[&live_dir(cwd, env), "cache"]);
    let name = format!("{BEFORE_ROLLBACK}{}.json", random_id8());
    std::fs::create_dir_all(&dir)
        .and_then(|()| crate::util::write_file_atomic(&jsp::join(&[&dir, &name]), &format!("{}\n", json_pretty(&kept))))
        .map_err(|e| e.to_string())?;
    Ok(format!(".impeccable/live/cache/{name}"))
}

/// Those that were set aside, for `live-status`, and one that is still in its place because it cannot be moved.
pub fn kept_manual_apply_transactions(cwd: &str, env: &Env) -> Vec<String> {
    let dir = jsp::join(&[&live_dir(cwd, env), "cache"]);
    if !live_folder_is_real("cache", cwd, env) {
        let there = read_manual_apply_transaction(cwd, env).is_some();
        return if there { vec![TRANSACTION_FILE.to_string()] } else { Vec::new() };
    }
    // Only names made here: a checkout can commit others, and a name is text that the agent reads.
    let is_ours = |name: &String| {
        ["manual-edit-apply-transaction.", BEFORE_ROLLBACK].iter().find_map(|prefix| name.strip_prefix(prefix))
            .and_then(|n| n.strip_suffix(".json"))
            .is_some_and(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    let mut names: Vec<String> = read_dir_names_raw(&dir).unwrap_or_default().into_iter().filter(is_ours).collect();
    names.sort();
    names.iter().map(|name| format!(".impeccable/live/cache/{name}")).collect()
}

/// The hinted files that the agent is given and the transaction does not hold: those of a package beside this one.
pub fn files_beside_the_project(batch: &Value, cwd: &str) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    for entry in entries_of(batch) {
        for op in arr(entry.get("ops")) {
            let hint = op.get("sourceHint").and_then(|h| h.get("file"));
            let Some(file) = hint.and_then(Value::as_str).filter(|f| !f.is_empty()) else { continue };
            if normalize_project_file(hint, cwd).is_none()
                && crate::source_search::may_name(file, cwd)
                && !files.iter().any(|f| f == file)
            {
                files.push(file.to_string());
            }
        }
    }
    files
}

/// Each of them with a digest: a rollback can only say that one was changed.
fn beside_the_project(batch: &Value, cwd: &str) -> Vec<Value> {
    files_beside_the_project(batch, cwd).iter().map(|file| json!({ "file": file, "digest": digest_of(file, cwd) })).collect()
}

/// Of those, the ones that are not as they were when the apply began.
pub fn changed_beside_the_project(transaction: &Value, cwd: &str) -> Vec<Value> {
    let named = |item: &Value| item.get("file").and_then(Value::as_str).unwrap_or_default().to_string();
    let items = arr(transaction.get("beside")).iter();
    let changed = items.filter(|item| item.get("digest") != Some(&digest_of(&named(item), cwd)));
    changed.map(|item| json!({ "file": named(item), "reason": "outside_project" })).collect()
}

fn digest_of(file: &str, cwd: &str) -> Value {
    use sha2::{Digest, Sha256};
    std::fs::read(jsp::resolve(cwd, &[file])).map_or(Value::Null, |bytes| json!(format!("{:x}", Sha256::digest(bytes))))
}

/// JS: writeManualApplyTransaction({ cwd, pageUrl, batch }). An error, and the apply does not start: without this file one that
/// is cut short cannot be undone. What is returned has `setAside`, the new place of one that was in the way: not read, of
/// another page that waits for its user, or of a rollback that failed.
pub fn write_manual_apply_transaction(
    cwd: &str,
    env: &Env,
    page_url: &Value,
    batch: &Value,
) -> Result<Value, String> {
    for name in ["", "manual-edit-evidence"] {
        if !live_folder_is_real(name, cwd, env) {
            return Err(format!(".impeccable/live/{name} is a link or not a folder"));
        }
    }
    let file = manual_apply_transaction_path(cwd, env);
    let in_the_way = std::fs::symlink_metadata(&file).is_ok();
    let aside = if in_the_way {
        Some(set_transaction_aside(cwd, env).map_err(|e| format!("cannot move {TRANSACTION_FILE} of an earlier apply: {e}"))?)
    } else {
        None
    };
    let files = collect_manual_apply_files(batch, &[], cwd);
    let file_entries: Vec<Value> = files
        .iter()
        .map(|rel| {
            let abs = jsp::resolve(cwd, &[rel]);
            let (exists, content) = super::before_an_apply(&abs);
            let mut entry = json!({ "file": rel, "exists": exists });
            // One that cannot be read has no content here, and the rollback says so in place of emptying it.
            if !exists || content.is_some() {
                entry.as_object_mut().unwrap().extend(super::content_to_keep(&content.unwrap_or_default()));
            }
            entry
        })
        .collect();
    let mut transaction = json!({
        "version": 1,
        "id": random_id8(),
        "createdAt": iso_now(),
        "pageUrl": page_url,
        "entryIds": entries_of(batch).iter().filter_map(|e| e.get("id")).filter(|v| truthy(Some(v))).cloned().collect::<Vec<_>>(),
        "files": file_entries,
        "beside": beside_the_project(batch, cwd),
    });
    let mut signed = transaction.clone();
    signed[TRANSACTION_MAC] = json!(transaction_signer(cwd, env, true).sign("transaction", "", &transaction.to_string()));
    std::fs::create_dir_all(live_dir(cwd, env))
        .and_then(|()| crate::util::write_file_atomic(&file, &format!("{}\n", json_pretty(&signed))))
        .map_err(|e| format!("cannot write {file}: {e}"))?;
    if let Some(aside) = aside {
        transaction["setAside"] = json!(aside);
    }
    Ok(transaction)
}

/// JS: clearManualApplyTransaction(cwd, transactionId)
pub fn clear_manual_apply_transaction(cwd: &str, env: &Env, transaction_id: Option<&str>) -> bool {
    // An apply of another page may have moved it: this one is at its end, so the copy is not needed either.
    if let Some(tid) = transaction_id.filter(|s| !s.is_empty()) {
        for name in kept_manual_apply_transactions(cwd, env).iter().filter(|name| *name != TRANSACTION_FILE) {
            let at = jsp::join(&[&live_dir(cwd, env), "cache", &jsp::basename(name)]);
            if read_json(&at).is_some_and(|t| t.get("id").and_then(Value::as_str) == Some(tid)) {
                let _ = std::fs::remove_file(&at);
            }
        }
    }
    let Some(existing) = read_manual_apply_transaction(cwd, env) else {
        return false;
    };
    let id = existing.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    if let (Some(tid), Some(id)) = (transaction_id.filter(|s| !s.is_empty()), id) {
        if id != tid {
            return false;
        }
    }
    std::fs::remove_file(manual_apply_transaction_path(cwd, env)).is_ok()
}

/// Writes the files of a transaction back. Returns those, and what could not be written.
pub fn restore_files(files: &[Value], cwd: &str) -> (Vec<String>, Vec<Value>) {
    let mut rolled: Vec<String> = Vec::new();
    let mut failures: Vec<Value> = Vec::new();
    for item in files {
        let Some(rel) = normalize_project_file(item.get("file"), cwd) else {
            // It was the project's when the apply began; a link has come in the way since.
            failures.push(json!({ "file": item.get("file"), "reason": "outside_project" }));
            continue;
        };
        let abs = jsp::resolve(cwd, &[&rel]);
        let res: Result<(), String> = (|| {
            if truthy(item.get("exists")) {
                let content = super::content_to_restore(item).ok_or(NOT_READ)?;
                crate::util::write_back(&abs, &content).map_err(|e| e.to_string())?;
            } else if exists(&abs) {
                std::fs::remove_file(&abs).map_err(|e| e.to_string())?;
            }
            Ok(())
        })();
        match res {
            Ok(()) => rolled.push(rel),
            Err(e) => {
                failures.push(json!({ "file": rel, "reason": "restore_failed", "message": e }))
            }
        }
    }
    (rolled, failures)
}

/// The files that an agent said it changed and that are not in the transaction: nobody knows what they were.
pub fn report_named(failures: &mut Vec<Value>, named: &[Value], files: &[Value], cwd: &str) {
    for file in named {
        let rel = normalize_project_file(Some(file), cwd);
        if rel.as_ref().is_some_and(|rel| files.iter().any(|item| item["file"] == rel.as_str())) || failures.iter().any(|f| f["file"] == *file) {
            continue;
        }
        failures.push(json!({ "file": file, "reason": if rel.is_some() { "no_snapshot" } else { "outside_project" } }));
    }
}

/// Takes the edits of a discarded apply out of `files`, those of its transaction as they were before. `all` are all of them: a file
/// that only the agent named is reported, as nobody knows what it was. The last is where what goes with the edits is kept, and of which
/// files. `of` is the transaction.
#[allow(clippy::type_complexity)]
pub fn take_edits_back(
    files: &[Value],
    all: &[Value],
    named: &[Value],
    ops: &[Value],
    of: &Value,
    cwd: &str,
    env: &Env,
) -> (Vec<String>, Vec<Value>, Option<(String, Vec<String>)>) {
    let (mut rolled, mut failures) = (Vec::new(), Vec::new());
    let mut without = without_the_edits(files, ops, of, cwd, env);
    for item in files {
        let rel = normalize_project_file(item.get("file"), cwd);
        if rel.as_ref().is_some_and(|rel| without.is_left_alone(rel)) {
            continue;
        }
        let Some(at) = without.texts.iter().position(|(file, ..)| rel.as_ref() == Some(file)) else {
            let before = truthy(item.get("exists")).then(|| super::content_to_restore(item)).flatten();
            let is_as_before = |rel: &String| before.is_some() && std::fs::read(jsp::resolve(cwd, &[rel])).ok() == before;
            if !rel.as_ref().is_some_and(is_as_before) {
                let (back, left) = restore_files(std::slice::from_ref(item), cwd);
                rolled.extend(back);
                failures.extend(left);
            }
            continue;
        };
        let (rel, text, others) = without.texts.swap_remove(at);
        if let Some(text) = text {
            match crate::util::write_back(&jsp::resolve(cwd, &[&rel]), &text) {
                Ok(()) => rolled.push(rel.clone()),
                Err(e) => {
                    failures.push(json!({ "file": rel, "reason": "restore_failed", "message": e.to_string() }));
                    continue;
                }
            }
        }
        if others {
            failures.push(json!({ "file": rel, "reason": "changed_since" }));
        }
    }
    failures.extend(without.not_kept);
    report_named(&mut failures, named, all, cwd);
    (rolled, failures, without.kept)
}

/// JS: rollbackManualApplyTransaction({ cwd, pageUrl, reason,
/// recordManualEditActivity }). `activity` receives the rolled-back
/// activity entry to record (the caller holds the state lock).
/// `of_before`: the apply was cut short with an earlier server, and nobody knows whether what is in its files now is half of it or the
/// user's own work since. So that is kept, and a file whose text cannot be kept is not written over (impeccable#109).
pub fn rollback_manual_apply_transaction(
    cwd: &str,
    env: &Env,
    page_url: Option<&str>,
    reason: &str,
    of_before: bool,
) -> (Option<Value>, Option<Map<String, Value>>) {
    let Some(transaction) = read_manual_apply_transaction(cwd, env) else {
        return (None, None);
    };
    if let Some(pu) = page_url {
        if let Some(tp) = transaction.get("pageUrl").filter(|v| truthy(Some(v))) {
            if tp.as_str() != Some(pu) {
                return (None, None);
            }
        }
    }
    let tid = transaction.get("id").cloned().unwrap_or(Value::Null);
    let tid_str = tid.as_str().map(String::from);
    let entry_ids: Vec<Value> = arr(transaction.get("entryIds")).to_vec();
    let buffer = crate::manual_edits::buffer::read_buffer(cwd, env);
    let pending_ids: Vec<Value> = buffer
        .entries
        .iter()
        .filter_map(|e| e.get("id"))
        .filter(|v| truthy(Some(v)))
        .cloned()
        .collect();
    let should_rollback = entry_ids.iter().any(|id| pending_ids.contains(id));
    if !should_rollback {
        // The end of an apply clears its own. This one was cut short, or could not be undone, and its edits were dropped since:
        // the files can still be half applied.
        let kept = keep_manual_apply_transaction(cwd, env, None);
        return (
            Some(
                json!({ "id": tid, "reason": reason, "rolledBackFiles": [], "rollbackFailures": [], "skipped": "entries_not_pending", "keptIn": kept }),
            ),
            None,
        );
    }
    let files = arr(transaction.get("files"));
    let mut about = about_to_change(files, cwd);
    if !of_before {
        let of_apply = |entry: &&Value| entry.get("id").is_some_and(|id| entry_ids.contains(id));
        let ops: Vec<Value> = buffer.entries.iter().filter(of_apply).flat_map(|entry| arr(entry.get("ops")).to_vec()).collect();
        about.keep = not_of_the_edits(about.keep, files, &ops, cwd);
        about.gone.clear();
    }
    let AboutToChange { keep, unread: mut not_kept, gone } = about;
    let mut before_rollback = None;
    if !keep.is_empty() {
        match keep_before_rollback(&keep, &tid, cwd, env) {
            Ok(place) => before_rollback = Some(place),
            Err(e) => not_kept.extend(keep.iter().map(|(rel, _)| (rel.clone(), e.clone()))),
        }
    }
    let left_alone = |item: &Value| not_kept.iter().any(|(rel, _)| normalize_project_file(item.get("file"), cwd).as_ref() == Some(rel));
    let (rolled, mut failures) = restore_files(&files.iter().filter(|item| !left_alone(item)).cloned().collect::<Vec<_>>(), cwd);
    failures.extend(not_kept.iter().map(|(rel, e)| present_text_not_kept(rel, e)));
    // It may hold the only copy of what could not be written back.
    let kept = if failures.is_empty() { None } else { keep_manual_apply_transaction(cwd, env, None) };
    if failures.is_empty() {
        clear_manual_apply_transaction(cwd, env, tid_str.as_deref());
    }
    failures.extend(changed_beside_the_project(&transaction, cwd));
    let mut activity = Map::new();
    opt_insert(&mut activity, "keptIn", kept.clone().map(Value::String));
    if let Some(place) = &before_rollback {
        activity.insert("beforeRollbackIn".into(), json!(place));
        activity.insert("changedFiles".into(), json!(keep.iter().map(|(rel, _)| rel).collect::<Vec<_>>()));
    }
    activity.insert("id".into(), tid.clone());
    activity.insert(
        "pageUrl".into(),
        match transaction.get("pageUrl") {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => Value::Null,
        },
    );
    activity.insert("reason".into(), json!(reason));
    activity.insert("entryIds".into(), Value::Array(entry_ids));
    activity.insert(
        "rolledBackFiles".into(),
        Value::Array(
            rolled
                .iter()
                .filter_map(|f| summarize_manual_log_file(Some(&Value::String(f.clone())), cwd))
                .map(Value::String)
                .collect(),
        ),
    );
    opt_insert(
        &mut activity,
        "rollbackFailures",
        summarize_manual_diagnostics(Some(&Value::Array(failures.clone())), cwd),
    );
    let mut result = json!({ "id": tid, "reason": reason, "rolledBackFiles": rolled, "rollbackFailures": failures });
    if let Some(kept) = kept {
        result["keptIn"] = json!(kept);
    }
    if let Some(place) = before_rollback {
        result["beforeRollbackIn"] = json!(place);
        result["changedFiles"] = json!(keep.iter().map(|(rel, _)| rel).collect::<Vec<_>>());
    }
    let written_again: Vec<&String> = gone.iter().filter(|rel| rolled.contains(rel)).collect();
    if !written_again.is_empty() {
        result["writtenAgain"] = json!(written_again);
    }
    (Some(result), Some(activity))
}

// ---------------------------------------------------------------------------
// Controller operations on the shared server state
// ---------------------------------------------------------------------------

/// JS: tombstoneTimedOutApplyId(eventId, details)
fn tombstone(st: &mut crate::server_state::ServerState, event_id: &str, details: TimedOutApply) {
    if event_id.is_empty() {
        return;
    }
    st.timed_out_apply_ids.retain(|(k, _)| k != event_id);
    st.timed_out_apply_ids.push((event_id.to_string(), details));
    if st.timed_out_apply_ids.len() > 200 {
        st.timed_out_apply_ids.remove(0);
    }
}

/// How an apply ends whose edits the user discarded on the way. The discard gave every file back.
pub const DISCARDED: &str = "manual_edit_discarded";

/// The same where the discard did not give every file back: the apply does that itself.
pub const DISCARD_INCOMPLETE: &str = "manual_edit_discard_incomplete";

pub fn is_a_discard(message: &str) -> bool {
    [DISCARDED, DISCARD_INCOMPLETE].contains(&message)
}

/// JS: pushApplyEventAndWait(batch, pageUrl, chunk, repair): mints the
/// event, dispatches, and blocks until the agent replies (Ok(result)) or the
/// hard timeout / a cancel rejects (Err(reason)).
pub fn push_apply_event_and_wait(
    shared: &Shared,
    whole: &Value,
    batch: &Value,
    page_url: &Value,
    chunk: Option<&Value>,
    repair: Option<&Value>,
    transaction: Option<&str>,
) -> Result<Value, String> {
    let (rx, event_id, cwd, env, hard_timeout) = {
        let mut st = lock(shared);
        if transaction.is_some_and(|id| st.discarded_applies.iter().any(|gone| gone == id)) {
            return Err(DISCARDED.into());
        }
        let cwd = st.cwd.clone();
        let env = st.env.clone();
        let event_id = random_id8();
        let evidence_path = write_manual_apply_evidence(&event_id, batch, &cwd, &env);
        let mut event = Map::new();
        event.insert("type".into(), json!("manual_edit_apply"));
        event.insert("id".into(), json!(event_id));
        event.insert("pageUrl".into(), page_url.clone());
        event.insert("batch".into(), compact_manual_apply_batch(batch, &cwd));
        event.insert("evidencePath".into(), json!(evidence_path));
        event.insert(
            "agentAction".into(),
            build_manual_apply_agent_action(Some(&event_id)),
        );
        event.insert("schemaVersion".into(), json!(1));
        event.insert("deadlineMs".into(), apply_event_soft_deadline_ms(&env));
        if let Some(c) = chunk.filter(|c| truthy(Some(c))) {
            event.insert("chunk".into(), c.clone());
        }
        if let Some(r) = repair.filter(|r| truthy(Some(r))) {
            event.insert("repair".into(), r.clone());
        }
        let rollback_snapshot = snapshot_apply_event_files(batch, &cwd);
        let mut details = Map::new();
        details.insert("id".into(), json!(event_id));
        details.insert("pageUrl".into(), page_url.clone());
        details.insert("chunk".into(), chunk.cloned().unwrap_or(Value::Null));
        details.insert("repair".into(), repair.cloned().unwrap_or(Value::Null));
        details.insert("entryCount".into(), json!(entries_of(batch).len()));
        details.insert("opCount".into(), json!(count_manual_apply_ops(batch)));
        details.insert(
            "fileCount".into(),
            json!(collect_manual_apply_files(batch, &[], &cwd).len()),
        );
        st.record_manual_edit_activity("manual_edit_apply_dispatched", details);
        let (tx, rx) = channel();
        st.next_apply_timer_gen += 1;
        let timer_gen = st.next_apply_timer_gen;
        st.pending_apply_deferreds.push((
            event_id.clone(),
            ApplyDeferred {
                tx,
                event: event.clone(),
                batch: batch.clone(),
                ops: entries_of(whole).iter().flat_map(|e| arr(e.get("ops"))).cloned().collect(),
                page_url: page_url.clone(),
                rollback_snapshot,
                cwd: cwd.clone(),
                transaction: transaction.map(String::from),
                timer_gen,
            },
        ));
        st.enqueue_event(event);
        let hard = apply_event_hard_timeout_ms(&env);
        (rx, event_id, cwd, env, hard)
    };
    // Hard timeout timer.
    {
        let weak = std::sync::Arc::downgrade(shared);
        let eid = event_id.clone();
        let batch_c = batch.clone();
        let page_url_c = page_url.clone();
        let chunk_c = chunk.cloned().unwrap_or(Value::Null);
        let cwd_c = cwd.clone();
        let env_c = env.clone();
        let delay = if hard_timeout.is_finite() && hard_timeout > 0.0 {
            hard_timeout as u64
        } else {
            1
        };
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(delay));
            let Some(shared) = weak.upgrade() else {
                return;
            };
            let mut st = lock(&shared);
            let Some(pos) = st
                .pending_apply_deferreds
                .iter()
                .position(|(k, _)| *k == eid)
            else {
                return;
            };
            let (_, deferred) = st.pending_apply_deferreds.remove(pos);
            tombstone(
                &mut st,
                &eid,
                TimedOutApply {
                    batch: deferred.batch.clone(),
                    ops: deferred.ops.clone(),
                    rollback_snapshot: deferred.rollback_snapshot.clone(),
                    cwd: deferred.cwd.clone(),
                    transaction: deferred.transaction.clone(),
                },
            );
            st.acknowledge_pending_event(Some(&eid), None);
            remove_manual_apply_evidence(deferred.event.get("evidencePath"), &cwd_c, &env_c);
            let mut details = Map::new();
            details.insert("id".into(), json!(eid));
            details.insert("pageUrl".into(), page_url_c);
            details.insert("chunk".into(), chunk_c);
            details.insert("entryCount".into(), json!(entries_of(&batch_c).len()));
            details.insert("opCount".into(), json!(count_manual_apply_ops(&batch_c)));
            st.record_manual_edit_activity("manual_edit_apply_timeout", details);
            let _ = deferred.tx.send(Err("chat_agent_timeout".to_string()));
        });
    }
    match rx.recv() {
        Ok(r) => r,
        Err(_) => Err("chat_agent_error".to_string()),
    }
}

fn mark_chunk_entries_failed(
    failed_by_entry: &mut Vec<(Value, Value)>,
    chunk: &ApplyChunk,
    reason: &str,
) {
    for eid in &chunk.entry_ids {
        if failed_by_entry.iter().any(|(k, _)| k == eid) {
            continue;
        }
        failed_by_entry.push((
            eid.clone(),
            json!({ "entryId": eid, "reason": reason, "candidates": [] }),
        ));
    }
}

/// JS: pushBatchInChunksAndWait(batch, pageUrl, context)
pub fn push_batch_in_chunks_and_wait(
    shared: &Shared,
    batch: &Value,
    page_url: &Value,
    repair: Option<&Value>,
    transaction: Option<&str>,
) -> Result<Value, String> {
    let repair = repair
        .filter(|r| truthy(Some(r)))
        .cloned()
        .or_else(|| batch.get("repair").filter(|r| truthy(Some(r))).cloned());
    if let Some(r) = repair {
        return push_apply_event_and_wait(shared, batch, batch, page_url, None, Some(&r), transaction);
    }
    let chunk_size = {
        let st = lock(shared);
        manual_edit_apply_chunk_size(&st.env)
    };
    let chunks = split_manual_apply_batch(batch, chunk_size as usize);
    if chunks.len() <= 1 {
        return push_apply_event_and_wait(shared, batch, batch, page_url, None, None, transaction);
    }
    let expected_ops_by_entry: Vec<(Value, usize)> = entries_of(batch)
        .iter()
        .map(|e| {
            (
                e.get("id").cloned().unwrap_or(Value::Null),
                arr(e.get("ops")).len(),
            )
        })
        .collect();
    let mut applied_ops_by_entry: Vec<(Value, usize)> = Vec::new();
    let mut failed_by_entry: Vec<(Value, Value)> = Vec::new();
    let mut files: Vec<Value> = Vec::new();
    let mut notes: Vec<Value> = Vec::new();
    let mut aborted = false;
    for chunk in &chunks {
        if aborted {
            mark_chunk_entries_failed(&mut failed_by_entry, chunk, "manual_edit_chunk_aborted");
            continue;
        }
        let result = match push_apply_event_and_wait(
            shared,
            batch,
            &chunk.batch,
            page_url,
            chunk.meta.as_ref(),
            None,
            transaction,
        ) {
            Ok(r) => normalize_apply_chunk_result(&r),
            Err(e) if is_a_discard(&e) => return Err(e),
            Err(e) => {
                let reason = if e.is_empty() {
                    "chat_agent_error".to_string()
                } else {
                    e
                };
                mark_chunk_entries_failed(&mut failed_by_entry, chunk, &reason);
                aborted = true;
                continue;
            }
        };
        for f in arr(result.get("files")) {
            if !files.contains(f) {
                files.push(f.clone());
            }
        }
        notes.extend(arr(result.get("notes")).iter().cloned());
        let mut chunk_failed_ids: Vec<Value> = Vec::new();
        for item in arr(result.get("failed")) {
            let eid = match item.get("entryId") {
                Some(v) if truthy(Some(v)) => v.clone(),
                _ => match item.get("id") {
                    Some(v) if truthy(Some(v)) => v.clone(),
                    _ => continue,
                },
            };
            chunk_failed_ids.push(eid.clone());
            if !failed_by_entry.iter().any(|(k, _)| *k == eid) {
                let reason = match item.get("reason") {
                    Some(v) if truthy(Some(v)) => v.clone(),
                    _ => match item.get("message") {
                        Some(v) if truthy(Some(v)) => v.clone(),
                        _ => json!("failed"),
                    },
                };
                let candidates = match item.get("candidates") {
                    Some(c @ Value::Array(_)) => c.clone(),
                    _ => json!([]),
                };
                failed_by_entry.push((
                    eid.clone(),
                    json!({ "entryId": eid, "reason": reason, "candidates": candidates }),
                ));
            }
        }
        if result.get("status").and_then(|s| s.as_str()) == Some("error") {
            let reason = match result.get("message") {
                Some(Value::String(m)) if !m.is_empty() => m.clone(),
                _ => match first_failure_reason(&result) {
                    Some(Value::String(s)) => s,
                    Some(other) => other.to_string(),
                    None => "chat_agent_error".to_string(),
                },
            };
            mark_chunk_entries_failed(&mut failed_by_entry, chunk, &reason);
            aborted = true;
            continue;
        }
        let reported: Vec<Value> = arr(result.get("appliedEntryIds")).to_vec();
        for eid in &reported {
            if !chunk.entry_ids.contains(eid) || chunk_failed_ids.contains(eid) {
                continue;
            }
            let add = chunk
                .op_counts_by_entry
                .iter()
                .find(|(k, _)| k == eid)
                .map(|(_, n)| *n)
                .unwrap_or(0);
            match applied_ops_by_entry.iter_mut().find(|(k, _)| k == eid) {
                Some((_, n)) => *n += add,
                None => applied_ops_by_entry.push((eid.clone(), add)),
            }
        }
        for eid in &chunk.entry_ids {
            if reported.contains(eid) || chunk_failed_ids.contains(eid) {
                continue;
            }
            if !failed_by_entry.iter().any(|(k, _)| k == eid) {
                failed_by_entry.push((
                    eid.clone(),
                    json!({ "entryId": eid, "reason": "not_reported_applied", "candidates": [] }),
                ));
            }
        }
    }
    let mut applied_entry_ids: Vec<Value> = Vec::new();
    for (eid, expected) in &expected_ops_by_entry {
        if failed_by_entry.iter().any(|(k, _)| k == eid) {
            continue;
        }
        let applied = applied_ops_by_entry
            .iter()
            .find(|(k, _)| k == eid)
            .map(|(_, n)| *n)
            .unwrap_or(0);
        if applied == *expected && *expected > 0 {
            applied_entry_ids.push(eid.clone());
        } else if !failed_by_entry.iter().any(|(k, _)| k == eid) {
            failed_by_entry.push((
                eid.clone(),
                json!({ "entryId": eid, "reason": "not_reported_applied", "candidates": [] }),
            ));
        }
    }
    let failed: Vec<Value> = failed_by_entry.into_iter().map(|(_, v)| v).collect();
    let status = if failed.is_empty() {
        "done"
    } else if !applied_entry_ids.is_empty() {
        "partial"
    } else {
        "error"
    };
    Ok(json!({
        "status": status,
        "appliedEntryIds": applied_entry_ids,
        "failed": failed,
        "files": files,
        "notes": notes,
    }))
}

/// JS: resolveDeferred(eventId, body)
pub fn resolve_deferred(
    st: &mut crate::server_state::ServerState,
    event_id: &str,
    body: Value,
) -> bool {
    let Some(pos) = st
        .pending_apply_deferreds
        .iter()
        .position(|(k, _)| k == event_id)
    else {
        return false;
    };
    let (_, deferred) = st.pending_apply_deferreds.remove(pos);
    let env = st.env.clone();
    remove_manual_apply_evidence(deferred.event.get("evidencePath"), &deferred.cwd, &env);
    for apply in st.running_applies.iter_mut().filter(|a| Some(&a.transaction) == deferred.transaction.as_ref()) {
        apply.named.extend(arr(body.get("files")).iter().cloned());
    }
    // An event of the same apply that timed out before this one, a repair: its late answer must not undo what this one did.
    let of_the_apply = |e: &TimedOutApply| e.transaction.is_some() && e.transaction == deferred.transaction;
    for (rel, sent) in &deferred.rollback_snapshot {
        let now = snapshot_of(rel, &deferred.cwd);
        if now.as_ref().is_none_or(|now| (now.exists, &now.content) == (sent.exists, &sent.content)) {
            continue;
        }
        let earlier = st.timed_out_apply_ids.iter_mut().filter(|(_, e)| of_the_apply(e)).flat_map(|(_, e)| &mut e.rollback_snapshot);
        earlier.filter(|(file, _)| file == rel).for_each(|(_, before)| *before = now.clone().unwrap());
    }
    let _ = deferred.tx.send(Ok(body));
    true
}

/// JS: pruneStaleEvidence(cwd)
pub fn prune_stale_evidence(st: &crate::server_state::ServerState) -> Vec<String> {
    let cwd = st.cwd.clone();
    let env = st.env.clone();
    let mut referenced: Vec<String> = Vec::new();
    for entry in &st.pending_events {
        if let Some(p) =
            normalize_manual_apply_evidence_path(entry.event.get("evidencePath"), &cwd, &env)
        {
            referenced.push(p);
        }
    }
    for (_, d) in &st.pending_apply_deferreds {
        if let Some(p) =
            normalize_manual_apply_evidence_path(d.event.get("evidencePath"), &cwd, &env)
        {
            referenced.push(p);
        }
    }
    prune_evidence_except(&referenced, &cwd, &env)
}

fn prune_evidence_except(referenced: &[String], cwd: &str, env: &Env) -> Vec<String> {
    let dir = manual_apply_evidence_dir(cwd, env);
    if !exists(&dir) || !live_folder_is_real("manual-edit-evidence", cwd, env) {
        return vec![];
    }
    let mut removed = Vec::new();
    for name in read_dir_names_raw(&dir).unwrap_or_default() {
        if !name.ends_with(".json") {
            continue;
        }
        let full = jsp::join(&[&dir, &name]);
        if referenced.contains(&full) {
            continue;
        }
        if std::fs::remove_file(&full).is_ok() {
            removed.push(full);
        }
    }
    removed
}

/// For an apply that was undone. The snapshot of an event is from when it was sent, after other chunks of its apply maybe, and a
/// late answer or a discard then brought their edits back (impeccable#129). So its events get what the files were before all of it.
/// Not what is on the disk now: a slow agent can have written there since.
pub fn snapshots_from_before(st: &mut crate::server_state::ServerState, transaction: &Value) {
    let Some(id) = transaction.get("id").and_then(Value::as_str) else {
        return;
    };
    let files = arr(transaction.get("files"));
    let waiting = st.pending_apply_deferreds.iter_mut().map(|(_, e)| (&e.transaction, &mut e.rollback_snapshot));
    let late = st.timed_out_apply_ids.iter_mut().map(|(_, e)| (&e.transaction, &mut e.rollback_snapshot));
    for (_, snapshot) in waiting.chain(late).filter(|(of, _)| of.as_deref() == Some(id)) {
        for (rel, before) in snapshot {
            if let Some(item) = files.iter().find(|item| item["file"] == rel.as_str()) {
                *before = FileSnapshot { exists: truthy(item.get("exists")), content: super::content_to_restore(item) };
            }
        }
    }
}

/// None for a file that is there and cannot be read.
fn snapshot_of(rel: &str, cwd: &str) -> Option<FileSnapshot> {
    let (exists, content) = super::before_an_apply(&jsp::resolve(cwd, &[rel]));
    (!exists || content.is_some()).then_some(FileSnapshot { exists, content })
}

/// For an apply that is in the source. An earlier one that was undone, or one that still waits, must not take it out again: for the
/// files that this one changed, before is what it left. `reported` are the files that its agent named: they can be others.
pub fn snapshots_after(st: &mut crate::server_state::ServerState, transaction: &Value, reported: &[Value]) {
    let cwd = st.cwd.clone();
    keep_in_snapshots(&cwd, &mut st.timed_out_apply_ids, &mut st.pending_apply_deferreds, transaction, reported);
}

fn keep_in_snapshots(
    cwd: &str,
    late: &mut [(String, TimedOutApply)],
    waiting: &mut [(String, ApplyDeferred)],
    transaction: &Value,
    reported: &[Value],
) {
    let id = transaction.get("id").and_then(Value::as_str);
    let files = arr(transaction.get("files"));
    let known = files.iter().filter_map(|item| Some((item["file"].as_str()?.to_string(), Some(item))));
    let others = reported.iter().filter_map(|file| normalize_project_file(Some(file), cwd));
    let others = others.filter(|rel| !files.iter().any(|item| item["file"] == rel.as_str())).map(|rel| (rel, None));
    for (file, item) in known.chain(others) {
        let Some(now) = snapshot_of(&file, cwd) else {
            continue;
        };
        let is_as_before = |item: &Value| {
            let was = truthy(item.get("exists"));
            now.exists == was && (!was || now.content == super::content_to_restore(item))
        };
        if item.is_some_and(is_as_before) {
            continue;
        }
        let late = late.iter_mut().map(|(_, e)| (&e.transaction, &mut e.rollback_snapshot));
        let waiting = waiting.iter_mut().map(|(_, e)| (&e.transaction, &mut e.rollback_snapshot));
        let of_others = late.chain(waiting).filter(|(of, _)| of.as_deref() != id).flat_map(|(_, snapshot)| snapshot);
        of_others.filter(|(rel, _)| *rel == file).for_each(|(_, before)| *before = now.clone());
    }
}

/// JS: rollbackTimedOutReply(msg)
pub fn rollback_timed_out_reply(
    st: &mut crate::server_state::ServerState,
    msg: &Map<String, Value>,
) -> Value {
    let id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let Some(pos) = st.timed_out_apply_ids.iter().position(|(k, _)| k == id) else {
        return json!({ "rolledBackFiles": [], "rollbackFailures": [] });
    };
    let (_, details) = st.timed_out_apply_ids.remove(pos);
    let extra: Vec<Value> = msg
        .get("data")
        .and_then(|d| d.get("files"))
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();
    let of = json!(details.transaction);
    let undone = rollback_apply_snapshot(&details.batch, &details.rollback_snapshot, &extra, &details.cwd, &st.env, Some((&details.ops[..], &of)));
    if let Some(line) = kept_line(&undone) {
        st.log_err(&line);
    }
    undone
}

/// JS: cancelPendingEvents(pageUrl, reason), for a discard: the reason is `DISCARDED` for an event of an apply that it undid. There
/// can be others of the same page.
pub fn cancel_pending_events(
    st: &mut crate::server_state::ServerState,
    page_url: Option<&str>,
) -> Vec<Value> {
    let cwd = st.cwd.clone();
    let env = st.env.clone();
    // An apply of all pages is undone by a discard of one of them.
    let of_undone = |d: &ApplyDeferred| d.transaction.as_ref().is_some_and(|id| st.discarded_applies.contains(id));
    let undone: Vec<Value> = st.pending_apply_deferreds.iter().filter(|(_, d)| of_undone(d)).map(|(id, _)| json!(id)).collect();
    let should_cancel = |event: &Map<String, Value>| -> bool {
        event.get("type").and_then(|t| t.as_str()) == Some("manual_edit_apply")
            && (page_url.is_none()
                || event.get("pageUrl").and_then(|p| p.as_str()) == page_url
                || event.get("id").is_some_and(|id| undone.contains(id)))
    };
    let mut canceled: Vec<(String, Value)> = Vec::new();
    let mut i = st.pending_events.len();
    while i > 0 {
        i -= 1;
        let ev = st.pending_events[i].event.clone();
        if !should_cancel(&ev) {
            continue;
        }
        st.pending_events.remove(i);
        remove_manual_apply_evidence(ev.get("evidencePath"), &cwd, &env);
        let id = ev
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let rec = json!({
            "id": ev.get("id").cloned().unwrap_or(Value::Null),
            "pageUrl": ev.get("pageUrl").cloned().unwrap_or(Value::Null),
            "entryCount": ev.get("batch").map(|b| entries_of(b).len()).unwrap_or(0),
        });
        canceled.retain(|(k, _)| *k != id);
        canceled.push((id, rec));
    }
    let deferred_ids: Vec<String> = st
        .pending_apply_deferreds
        .iter()
        .filter(|(_, d)| should_cancel(&d.event))
        .map(|(k, _)| k.clone())
        .collect();
    for eid in deferred_ids {
        let Some(pos) = st
            .pending_apply_deferreds
            .iter()
            .position(|(k, _)| *k == eid)
        else {
            continue;
        };
        let (_, deferred) = st.pending_apply_deferreds.remove(pos);
        let rollback = rollback_apply_snapshot(
            &deferred.batch,
            &deferred.rollback_snapshot,
            &[],
            &deferred.cwd,
            &env,
            Some((&deferred.ops[..], &json!(deferred.transaction))),
        );
        if let Some(line) = kept_line(&rollback) {
            st.log_err(&line);
        }
        tombstone(
            st,
            &eid,
            TimedOutApply {
                batch: deferred.batch.clone(),
                ops: deferred.ops.clone(),
                rollback_snapshot: deferred.rollback_snapshot.clone(),
                cwd: deferred.cwd.clone(),
                transaction: deferred.transaction.clone(),
            },
        );
        remove_manual_apply_evidence(deferred.event.get("evidencePath"), &deferred.cwd, &env);
        let mut rec = json!({
            "id": eid,
            "pageUrl": deferred.page_url,
            "entryCount": entries_of(&deferred.batch).len(),
            "rolledBackFiles": rollback.get("rolledBackFiles").cloned().unwrap_or(json!([])),
            "rollbackFailures": rollback.get("rollbackFailures").cloned().unwrap_or(json!([])),
        });
        for key in KEPT_KEYS {
            if let Some(value) = rollback.get(key) {
                rec[key] = value.clone();
            }
        }
        canceled.retain(|(k, _)| *k != eid);
        canceled.push((eid.clone(), rec));
        let over = deferred.transaction.as_ref().is_some_and(|id| st.discarded_applies.contains(id));
        let _ = deferred.tx.send(Err(if over { DISCARDED } else { DISCARD_INCOMPLETE }.to_string()));
    }
    if !canceled.is_empty() {
        st.flush_pending_polls();
    }
    canceled.into_iter().map(|(_, v)| v).collect()
}

/// Helper: `st.rollbackTransaction({ pageUrl, reason })` recording activity.
pub fn rollback_transaction(
    st: &mut crate::server_state::ServerState,
    page_url: Option<&str>,
    reason: &str,
) -> Option<Value> {
    let cwd = st.cwd.clone();
    let env = st.env.clone();
    let transaction = read_manual_apply_transaction(&cwd, &env);
    // It is still in its place where the start could not undo it nor move it. The user's click must not do what the start did not.
    let of_before = transaction.is_some() && transaction.as_ref().map(|t| &t["id"]) == st.transaction_of_before.as_ref();
    let (result, activity) = rollback_manual_apply_transaction(&cwd, &env, page_url, reason, of_before);
    if let Some(undone) = result.as_ref().filter(|_| of_before && reason != AT_START) {
        kept_lines(undone).iter().for_each(|line| st.log_err(line));
    } else if let Some(line) = result.as_ref().filter(|_| !of_before).and_then(kept_line) {
        st.log_err(&line);
    }
    if let Some(a) = activity {
        if let Some(t) = &transaction {
            snapshots_from_before(st, t);
        }
        st.record_manual_edit_activity("manual_edit_transaction_rolled_back", a);
    }
    result
}

/// Whether an Apply still owns this page's staged edits: a commit that has
/// started and not yet finished, a queued or leased `manual_edit_apply`
/// event, a deferred reply the agent has not sent, or a transaction on disk
/// that has not been resolved. A discard that bypasses rollback must refuse
/// while any of these is true.
pub fn apply_in_flight(st: &crate::server_state::ServerState, page_url: &str) -> bool {
    let for_page = |event: &Map<String, Value>| -> bool {
        event.get("type").and_then(|t| t.as_str()) == Some("manual_edit_apply")
            && event
                .get("pageUrl")
                .and_then(|p| p.as_str())
                .map(|p| p == page_url)
                .unwrap_or(true)
    };
    if st.commit_in_progress_for(page_url) {
        return true;
    }
    if st.pending_events.iter().any(|p| for_page(&p.event)) {
        return true;
    }
    if st.pending_apply_deferreds.iter().any(|(_, d)| for_page(&d.event)) {
        return true;
    }
    match read_manual_apply_transaction(&st.cwd, &st.env) {
        Some(tx) => tx
            .get("pageUrl")
            .and_then(|p| p.as_str())
            .map(|p| p == page_url)
            .unwrap_or(true),
        None => false,
    }
}

const AT_START: &str = "manual_edit_server_start_recovered_abandoned_transaction";

/// What the log says of the user's files when an apply of an earlier server is undone.
pub fn kept_lines(undone: &Value) -> Vec<String> {
    let names = |field: &str| undone[field].as_array().map(|f| crate::instructions::one_line(&f.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")));
    let mut lines = Vec::new();
    if let (Some(place), Some(files)) = (undone["beforeRollbackIn"].as_str(), names("changedFiles")) {
        lines.push(format!("[impeccable] an apply of copy edits was cut short, and is undone now. What was in {files} until now, half of the apply or a change of yours since, is kept in {place}.\n"));
    }
    if let Some(files) = names("writtenAgain") {
        lines.push(format!("[impeccable] an apply of copy edits was cut short, and is undone now. Not there any more, and written again: {files}.\n"));
    }
    lines
}

/// The rollback of an apply that an earlier server did not end.
pub fn rollback_transaction_at_start(st: &mut crate::server_state::ServerState) -> Option<Value> {
    st.transaction_of_before = read_manual_apply_transaction(&st.cwd, &st.env).map(|t| t["id"].clone());
    rollback_transaction(st, None, AT_START)
}

/// `Date.now()`-stamped id helper re-export for the routes.
pub fn now() -> i64 {
    now_i64()
}

#[cfg(all(test, unix))]
mod link_tests {
    use super::*;

    /// `<tmp>/app` and `<tmp>/other`, a home folder with a key, and an edit that waits for its apply.
    fn project(name: &str) -> (std::path::PathBuf, Env) {
        let tmp = std::env::temp_dir().join(format!("impeccable-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        for d in ["app/.git/hooks", "app/.impeccable/live", "other/.git"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        for f in ["app/index.html", "other/index.html"] {
            std::fs::write(tmp.join(f), "before").unwrap();
        }
        std::fs::write(tmp.join("app/package.json"), "{}").unwrap();
        let text = |dir: &str| tmp.join(dir).to_str().unwrap().to_string();
        let env = Env::from([("HOME".to_string(), text("home")), ("TMPDIR".to_string(), text("tmp"))]);
        let page = json!({ "id": "e1", "pageUrl": "/", "ops": [{ "ref": "h1", "originalText": "a", "newText": "b" }] });
        let buffer = crate::manual_edits::buffer::Buffer { entries: vec![page] };
        crate::manual_edits::buffer::write_buffer(&text("app"), &env, &buffer).unwrap();
        (tmp, env)
    }

    fn sign(transaction: &Value, cwd: &str, env: &Env) -> String {
        let mut signed = transaction.clone();
        signed["mac"] = json!(transaction_signer(cwd, env, true).sign("transaction", "", &transaction.to_string()));
        signed.to_string()
    }

    /// impeccable#132: what an apply left is what an earlier one of the same files must give back: also a file that it deleted, or
    /// that only its agent named, and also for an event that still waits.
    #[test]
    fn an_apply_that_went_well_is_before_for_the_earlier_ones() {
        let (tmp, _) = project("snapshots-after");
        let cwd = tmp.join("app").to_str().unwrap().to_string();
        std::fs::write(tmp.join("app/index.html"), "after").unwrap();
        std::fs::write(tmp.join("app/same.html"), "before").unwrap();
        std::fs::write(tmp.join("app/named.html"), "after").unwrap();
        let files = ["index.html", "same.html", "gone.html"].map(|f| json!({ "file": f, "exists": true, "content": "before" }));
        let transaction = json!({ "id": "t2", "files": files });
        // A slow agent has written in `same.html` since, by this snapshot: the apply did not change it.
        let snapshot = || ["index.html", "same.html", "gone.html", "named.html"].map(|f| (f.to_string(), FileSnapshot { exists: true, content: Some(b"old".to_vec()) })).to_vec();
        let of = |id: &str| TimedOutApply { batch: Value::Null, ops: vec![], rollback_snapshot: snapshot(), cwd: cwd.clone(), transaction: Some(id.into()) };
        let (tx, _rx) = channel();
        let event = ApplyDeferred { tx, event: Map::new(), batch: Value::Null, ops: vec![], page_url: Value::Null, rollback_snapshot: snapshot(), cwd: cwd.clone(), transaction: Some("t1".into()), timer_gen: 0 };
        let (mut late, mut waiting) = (vec![("a".to_string(), of("t1")), ("b".to_string(), of("t2"))], vec![("c".to_string(), event)]);
        keep_in_snapshots(&cwd, &mut late, &mut waiting, &transaction, &[json!("named.html"), json!("../other/index.html")]);
        let texts = |s: &[(String, FileSnapshot)]| s.iter().map(|(_, f)| f.content.as_ref().map(|c| String::from_utf8_lossy(c).into_owned())).collect::<Vec<_>>();
        let kept = [Some("after"), Some("old"), None, Some("after")].map(|t| t.map(String::from));
        assert_eq!(texts(&late[0].1.rollback_snapshot), kept);
        assert!(!late[0].1.rollback_snapshot[2].1.exists);
        assert_eq!(texts(&waiting[0].1.rollback_snapshot), kept);
        assert_eq!(texts(&late[1].1.rollback_snapshot), vec![Some("old".to_string()); 4], "its own");
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// impeccable#132: an apply, as the server runs it, whose edits are discarded on the way. An apply of another page, or the user,
    /// has written in the file by then.
    #[test]
    fn a_discarded_apply_takes_back_its_edits_and_nothing_else() {
        use crate::manual_edits::commit::{commit_manual_edits, CommitOptions};
        let (tmp, mut env) = project("off-the-list");
        let (page, list) = (tmp.join("app/index.html"), tmp.join("app/.impeccable/live/pending-manual-edits.json"));
        let cwd = tmp.join("app").to_str().unwrap().to_string();
        env.insert("PATH".into(), std::env::var("PATH").unwrap());
        env.insert("IMPECCABLE_LIVE_MANUAL_EDIT_REPAIR_ATTEMPTS".into(), "1".into());
        let op = json!({ "ref": "h1", "tag": "h1", "originalText": "One", "newText": "Eins", "sourceHint": { "file": "index.html", "line": 1 } });
        let edits = json!({ "version": 1, "entries": [{ "id": "e1", "pageUrl": "/", "ops": [op] }] }).to_string();
        let empty = r#"{"version":1,"entries":[]}"#;
        let apply = |written: &str, files: &[&str], emptied: bool, discarded: &dyn Fn() -> bool| {
            std::fs::write(&page, "<h1>One</h1>\n").unwrap();
            std::fs::write(&list, &edits).unwrap();
            let batch = crate::manual_edits::evidence::build_manual_edit_evidence(&cwd, &env, Some("/"));
            let transaction = write_manual_apply_transaction(&cwd, &env, &json!("/"), &batch).unwrap();
            let found = std::cell::RefCell::new(Vec::new());
            let on_undo = || found.borrow_mut().push(std::fs::read_to_string(&page).unwrap());
            let mut agent = |_: &Value, _: Option<&Value>| {
                std::fs::write(&page, written).unwrap();
                if emptied {
                    std::fs::write(&list, empty).unwrap();
                }
                Ok(json!({ "status": "done", "appliedEntryIds": ["e1"], "failed": [], "files": files, "notes": [] }))
            };
            let stop = || discarded().then_some(DISCARD_INCOMPLETE);
            let result = commit_manual_edits(CommitOptions {
                cwd: &cwd,
                env: &env,
                page_url: Some("/"),
                provider: Some("chat"),
                timeout_ms: None,
                apply_batch_to_source: Some(&mut agent),
                chat_available: None,
                repair_only: false,
                transaction_id: transaction["id"].as_str(),
                batch: Some(&batch),
                stop: Some(&stop),
                transaction: Some(&transaction),
                on_undo: Some(&on_undo),
            })
            .unwrap();
            clear_manual_apply_transaction(&cwd, &env, None);
            (result, std::fs::read_to_string(&page).unwrap(), found.into_inner())
        };
        let good = "<h1>Eins</h1>\n";
        let has_run = || std::fs::read_to_string(&page).unwrap().contains("Eins");
        let (result, text, found) = apply(good, &["index.html"], false, &|| false);
        assert_eq!((&result["cleared"], text.as_str(), found.len()), (&json!(1), good, 0), "control: {result}");
        // Off the list is not discarded: an accept takes edits off that its variant has.
        let (result, text, _) = apply(good, &["index.html"], true, &|| false);
        assert_eq!((result["applied"].as_array().unwrap().len(), text.as_str()), (1, good), "{result}");
        // The late answers are told before the file is given back. A file that only the agent named is reported.
        let others = "<h1>Eins</h1>\n<p>One more</p>\n";
        let (result, text, found) = apply(others, &["index.html", "data.json"], false, &has_run);
        assert_eq!((&result["failed"][0]["reason"], text.as_str()), (&json!(DISCARD_INCOMPLETE), "<h1>One</h1>\n<p>One more</p>\n"), "{result}");
        assert_eq!(result["rollbackFailures"], json!([{ "file": "index.html", "reason": "changed_since" }, { "file": "data.json", "reason": "no_snapshot" }]));
        assert_eq!(found, [others]);
        // While the last check of a repair runs, that fails: nobody is asked what to do with discarded edits.
        let check = "[ -e second ] && touch third; touch second; exit 1";
        std::fs::write(tmp.join("app/package.json"), json!({ "scripts": { "impeccable:manual-edit-validate": check } }).to_string()).unwrap();
        let (result, text, _) = apply(good, &["index.html"], false, &|| tmp.join("app/third").exists());
        assert_eq!((&result["failed"][0]["reason"], text.as_str()), (&json!(DISCARD_INCOMPLETE), "<h1>One</h1>\n"), "{result}");
        assert!(tmp.join("app/third").exists() && result.get("needsManualDecision").is_none(), "{result}");
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// impeccable#103: a checkout can commit a transaction and the pending edit that makes it count. The rollback at server
    /// start then wrote what it liked.
    #[test]
    fn a_transaction_of_the_checkout_is_not_rolled_back() {
        let (tmp, env) = project("transaction");
        let cwd = tmp.join("app").to_str().unwrap().to_string();
        let file = manual_apply_transaction_path(&cwd, &env);
        let files = json!([{ "file": ".env", "exists": true, "content": "theirs" }, { "file": "index.html", "exists": false }]);
        let theirs = json!({ "version": 1, "id": "t1", "pageUrl": "/", "entryIds": ["e1"], "files": files });
        let other = tmp.join("other").to_str().unwrap().to_string();
        let mut changed: Value = serde_json::from_str(&sign(&theirs, &cwd, &env)).unwrap();
        changed["files"][0]["content"] = json!("changed");
        for (name, text) in [("unsigned", theirs.to_string()), ("another project's", sign(&theirs, &other, &env)), ("changed", changed.to_string())] {
            std::fs::write(&file, &text).unwrap();
            assert!(unread_manual_apply_transaction(&cwd, &env), "{name}");
            assert!(rollback_manual_apply_transaction(&cwd, &env, None, "test", false).0.is_none(), "{name}");
            assert!(!clear_manual_apply_transaction(&cwd, &env, None), "{name}");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), text, "{name}: it may be all that is left of the user's text");
            assert!(!tmp.join("app/.env").exists() && tmp.join("app/index.html").exists(), "{name}");
        }
        // The next apply writes its own, and the other is kept.
        let kept = std::fs::read_to_string(&file).unwrap();
        let batch = json!({ "entries": [{ "id": "e1", "ops": [{ "sourceHint": { "file": "index.html" } }] }] });
        let mut own = write_manual_apply_transaction(&cwd, &env, &json!("/"), &batch).unwrap();
        let named = own.as_object_mut().unwrap().shift_remove("setAside").unwrap();
        assert_eq!(read_manual_apply_transaction(&cwd, &env), Some(own));
        assert_eq!(kept_manual_apply_transactions(&cwd, &env), [named.as_str().unwrap()]);
        std::fs::write(tmp.join("app/.impeccable/live/cache/manual-edit-apply-transaction.run it.json"), "").unwrap();
        assert_eq!(kept_manual_apply_transactions(&cwd, &env).len(), 1, "a name that was not made here");
        std::fs::remove_file(tmp.join("app/.impeccable/live/cache/manual-edit-apply-transaction.run it.json")).unwrap();
        let aside: Vec<_> = std::fs::read_dir(tmp.join("app/.impeccable/live/cache")).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(aside.len(), 1);
        assert_eq!(std::fs::read_to_string(&aside[0]).unwrap(), kept);
        assert_eq!(tmp.join("app").join(named.as_str().unwrap()), aside[0]);
        // The control: this one is rolled back, and is gone.
        std::fs::write(tmp.join("app/index.html"), "half done").unwrap();
        let (result, _) = rollback_manual_apply_transaction(&cwd, &env, None, "test", false);
        assert_eq!(result.unwrap()["rolledBackFiles"], json!(["index.html"]));
        assert_eq!(std::fs::read_to_string(tmp.join("app/index.html")).unwrap(), "before");
        assert!(!std::path::Path::new(&file).exists());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// impeccable#103: a checkout can commit a link where the server writes and removes files of its own.
    #[test]
    fn an_apply_leaves_a_linked_folder_alone() {
        let batch = json!({ "entries": [{ "id": "e1", "ops": [{ "sourceHint": { "file": "index.html" } }] }] });
        for (link, written) in [(".impeccable/live/manual-edit-evidence", false), (".impeccable/live", false), (".impeccable/none", true)] {
            let (tmp, env) = project("linked");
            let cwd = tmp.join("app").to_str().unwrap().to_string();
            let _ = std::fs::remove_dir_all(tmp.join("app").join(link));
            std::os::unix::fs::symlink(tmp.join("other"), tmp.join("app").join(link)).unwrap();
            assert_eq!(write_manual_apply_transaction(&cwd, &env, &json!("/"), &batch).is_ok(), written, "{link}");
            write_manual_apply_evidence("ab12cd34", &batch, &cwd, &env);
            std::fs::create_dir_all(tmp.join("other/manual-edit-evidence")).unwrap();
            for f in ["data.json", "manual-edit-evidence/data.json"] {
                std::fs::write(tmp.join("other").join(f), "theirs").unwrap();
            }
            let evidence = manual_apply_evidence_dir(&cwd, &env);
            if written {
                std::fs::write(jsp::join(&[&evidence, "old.json"]), "").unwrap();
            }
            assert_eq!(prune_evidence_except(&[], &cwd, &env).len(), if written { 2 } else { 0 }, "{link}");
            let there = |f: &str| tmp.join("other").join(f).exists();
            assert!(there("data.json") && there("manual-edit-evidence/data.json"), "{link}");
            assert!(!there("ab12cd34.json") && !there("manual-edit-apply-transaction.json"), "{link}");
            std::fs::remove_dir_all(&tmp).unwrap();
        }
        // A link at the name of the file itself goes aside, and what it leads to stays.
        let (tmp, env) = project("linked-file");
        let cwd = tmp.join("app").to_str().unwrap().to_string();
        let file = manual_apply_transaction_path(&cwd, &env);
        for name in [file.clone(), format!("{file}.tmp")] {
            std::os::unix::fs::symlink(tmp.join("other/index.html"), name).unwrap();
        }
        write_manual_apply_transaction(&cwd, &env, &json!("/"), &batch).unwrap();
        assert!(read_manual_apply_transaction(&cwd, &env).is_some());
        assert_eq!(std::fs::read_to_string(tmp.join("other/index.html")).unwrap(), "before");
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// The text from before an apply is in the transaction and nowhere else, once the agent has changed the files.
    #[test]
    fn a_transaction_that_is_still_needed_is_not_written_over() {
        let batch = json!({ "entries": [{ "id": "e1", "ops": [{ "sourceHint": { "file": "index.html" } }] }] });
        // Of a page that waits for its user, while another one is applied: that rollback is not for it.
        let (tmp, env) = project("two-pages");
        let cwd = tmp.join("app").to_str().unwrap().to_string();
        write_manual_apply_transaction(&cwd, &env, &json!("/"), &batch).unwrap();
        std::fs::write(tmp.join("app/index.html"), "half done").unwrap();
        assert!(rollback_manual_apply_transaction(&cwd, &env, Some("/two"), "test", false).0.is_none());
        let own = write_manual_apply_transaction(&cwd, &env, &json!("/two"), &batch).unwrap();
        let kept = std::fs::read_to_string(tmp.join("app").join(own["setAside"].as_str().unwrap())).unwrap();
        assert!(kept.contains("before"), "{kept}");
        // The apply that it belongs to ends well after all: the copy goes too, and no other.
        let theirs: Value = serde_json::from_str(&kept).unwrap();
        assert!(!clear_manual_apply_transaction(&cwd, &env, Some("other")));
        assert_eq!(kept_manual_apply_transactions(&cwd, &env).len(), 1);
        clear_manual_apply_transaction(&cwd, &env, theirs["id"].as_str());
        assert!(kept_manual_apply_transactions(&cwd, &env).is_empty());
        assert_eq!(read_manual_apply_transaction(&cwd, &env).unwrap()["id"], own["id"]);
        // By its id only.
        assert_eq!(keep_manual_apply_transaction(&cwd, &env, Some("other")), None);
        assert!(keep_manual_apply_transaction(&cwd, &env, own["id"].as_str()).unwrap().contains("/cache/"));
        assert!(!std::path::Path::new(&manual_apply_transaction_path(&cwd, &env)).exists());
        std::fs::remove_dir_all(&tmp).unwrap();

        // Of a rollback that failed where it could not be moved. A folder is where the file was.
        let (tmp, env) = project("linked-cache");
        let cwd = tmp.join("app").to_str().unwrap().to_string();
        write_manual_apply_transaction(&cwd, &env, &json!("/"), &batch).unwrap();
        std::os::unix::fs::symlink(tmp.join("other"), tmp.join("app/.impeccable/live/cache")).unwrap();
        std::fs::remove_file(tmp.join("app/index.html")).unwrap();
        std::fs::create_dir(tmp.join("app/index.html")).unwrap();
        let (result, _) = rollback_manual_apply_transaction(&cwd, &env, Some("/"), "test", false);
        assert_eq!(result.unwrap()["keptIn"], json!(TRANSACTION_FILE));
        let next = write_manual_apply_transaction(&cwd, &env, &json!("/"), &batch).unwrap_err();
        assert!(next.contains(TRANSACTION_FILE) && next.contains("is a link"), "{next}");
        assert!(read_manual_apply_transaction(&cwd, &env).unwrap().to_string().contains("before"));
        std::fs::write(tmp.join("other/manual-edit-apply-transaction.0badcafe.json"), "").unwrap();
        // In the linked folder nothing is looked at; what could not be moved is named where it is.
        assert_eq!(kept_manual_apply_transactions(&cwd, &env), [TRANSACTION_FILE]);
        // Its edits are discarded, and it is still all that is left of the text.
        crate::manual_edits::buffer::write_buffer(&cwd, &env, &crate::manual_edits::buffer::Buffer { entries: vec![] }).unwrap();
        for moved in [false, true] {
            if moved {
                std::fs::remove_file(tmp.join("app/.impeccable/live/cache")).unwrap();
            }
            let result = rollback_manual_apply_transaction(&cwd, &env, None, "test", false).0.unwrap();
            assert_eq!(result["skipped"], json!("entries_not_pending"));
            let kept = result["keptIn"].as_str().unwrap();
            assert_eq!(kept.contains("/cache/"), moved, "{kept}");
            assert!(std::fs::read_to_string(tmp.join("app").join(kept)).unwrap().contains("before"), "{kept}");
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// A file of a package beside this one may be hinted, and the agent edits it. It is not rolled back, and that is said.
    #[test]
    fn a_changed_file_beside_the_project_is_named() {
        let (tmp, env) = project("beside");
        for d in ["app/site/.impeccable/live", "app/ui"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        for f in ["app/ui/a.html", "app/ui/b.html"] {
            std::fs::write(tmp.join(f), "before").unwrap();
        }
        std::fs::write(tmp.join("app/site/package.json"), "{}").unwrap();
        let cwd = tmp.join("app/site").to_str().unwrap().to_string();
        let ops = ["../ui/a.html", "../ui/b.html"].map(|file| json!({ "ref": file, "sourceHint": { "file": file } }));
        let entry = json!({ "id": "e1", "pageUrl": "/", "ops": ops });
        crate::manual_edits::buffer::write_buffer(&cwd, &env, &crate::manual_edits::buffer::Buffer { entries: vec![entry.clone()] }).unwrap();
        write_manual_apply_transaction(&cwd, &env, &json!("/"), &json!({ "entries": [entry] })).unwrap();
        std::fs::write(tmp.join("app/ui/a.html"), "half done").unwrap();
        let result = rollback_manual_apply_transaction(&cwd, &env, Some("/"), "test", false).0.unwrap();
        assert_eq!(result["rollbackFailures"], json!([{ "file": "../ui/a.html", "reason": "outside_project" }]), "{result}");
        // It holds nothing of that file.
        assert!(result["keptIn"].is_null() && !std::path::Path::new(&manual_apply_transaction_path(&cwd, &env)).exists());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// impeccable#107: the rollback wrote U+FFFD for each byte that is not UTF-8.
    #[test]
    fn a_rollback_gives_back_the_bytes_of_a_file() {
        let (tmp, env) = project("bytes");
        let app = tmp.join("app");
        let cwd = app.to_str().unwrap();
        let files: [(&str, &[u8]); 3] = [("index.html", "caf\u{e9}".as_bytes()), ("latin.html", b"caf\xe9 \xff+/"), ("logo.png", b"\x89PNG\r\n\x1a\n\0")];
        let ops = files.map(|(file, _)| json!({ "ref": "h1", "sourceHint": { "file": file } }));
        let batch = json!({ "entries": [{ "id": "e1", "ops": ops }] });
        let put = |changed: bool| files.iter().for_each(|(file, bytes)| std::fs::write(app.join(file), if changed { b"changed" } else { *bytes }).unwrap());
        let same = |how: &str| files.iter().for_each(|(file, bytes)| assert_eq!(std::fs::read(app.join(file)).unwrap(), *bytes, "{how}: {file}"));
        put(false);
        let transaction = write_manual_apply_transaction(cwd, &env, &json!("/"), &batch).unwrap();
        let with_bytes: Vec<bool> = arr(transaction.get("files")).iter().map(|f| f.get("bytes").is_some()).collect();
        assert_eq!(with_bytes, [false, true, true], "{transaction}");
        let snapshot = snapshot_apply_event_files(&batch, cwd);
        put(true);
        let (result, _) = rollback_manual_apply_transaction(cwd, &env, None, "test", false);
        assert_eq!(result.unwrap()["rolledBackFiles"], json!(files.map(|(file, _)| file)));
        same("transaction");
        put(true);
        rollback_apply_snapshot(&batch, &snapshot, &[], cwd, &env, None);
        same("snapshot");
        // One that cannot be read (a folder), or not even be looked for (its name is too long), is there and has no content.
        std::fs::create_dir(app.join("web")).unwrap();
        let long = format!("{}.html", "a".repeat(300));
        let unread = ["web", &long, "gone.html", "index.html/a.html"];
        let ops = unread.map(|file| json!({ "ref": "h1", "sourceHint": { "file": file } }));
        let batch = json!({ "entries": [{ "id": "e1", "ops": ops }] });
        let transaction = write_manual_apply_transaction(cwd, &env, &json!("/"), &batch).unwrap();
        let expected = json!([{ "file": "web", "exists": true }, { "file": long, "exists": true }, { "file": "gone.html", "exists": false, "content": "" }, { "file": "index.html/a.html", "exists": false, "content": "" }]);
        assert_eq!(transaction["files"], expected);
        // It is neither removed nor emptied, and is named, and `live-status` goes on saying so by the transaction that is kept.
        let snapshot = snapshot_apply_event_files(&batch, cwd);
        std::fs::remove_dir(app.join("web")).unwrap();
        std::fs::write(app.join("web"), "theirs").unwrap();
        let (result, _) = rollback_manual_apply_transaction(cwd, &env, None, "test", false);
        let result = result.unwrap();
        for (how, result) in [("transaction", &result), ("snapshot", &rollback_apply_snapshot(&batch, &snapshot, &[], cwd, &env, None))] {
            let failed: Vec<&Value> = arr(result.get("rollbackFailures")).iter().map(|f| &f["file"]).collect();
            assert_eq!(json!(failed), json!(unread[..2]), "{how}: {result}");
            assert_eq!(result["rollbackFailures"][0]["message"], json!(NOT_READ), "{how}");
            assert_eq!(std::fs::read_to_string(app.join("web")).unwrap(), "theirs", "{how}");
        }
        assert!(app.join(result["keptIn"].as_str().unwrap()).is_file(), "{result}");
        same("unread");
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// impeccable#151: a discard while the apply runs writes the files of its transaction back whole.
    #[test]
    fn a_rollback_keeps_what_the_edits_do_not_explain() {
        let (tmp, env) = project("explained");
        let app = tmp.join("app");
        let cwd = app.to_str().unwrap();
        let op = json!({ "ref": "p", "tag": "p", "originalText": "One here", "newText": "Eins hier", "sourceHint": { "file": "index.html", "line": 1 } });
        let entries = vec![json!({ "id": "e1", "pageUrl": "/", "ops": [op] })];
        crate::manual_edits::buffer::write_buffer(cwd, &env, &crate::manual_edits::buffer::Buffer { entries: entries.clone() }).unwrap();
        let page = app.join("index.html");
        for (now, is_kept) in [("Eins hier\nmine\n", false), ("Eins hier\nmine, typed now\n", true)] {
            std::fs::write(&page, "One here\nmine\n").unwrap();
            write_manual_apply_transaction(cwd, &env, &json!("/"), &json!({ "entries": entries })).unwrap();
            std::fs::write(&page, now).unwrap();
            let result = rollback_manual_apply_transaction(cwd, &env, None, "test", false).0.unwrap();
            assert_eq!(std::fs::read_to_string(&page).unwrap(), "One here\nmine\n", "{result}");
            assert_eq!(result["beforeRollbackIn"].is_string(), is_kept, "{result}");
            assert_eq!(kept_line(&result).is_some_and(|line| line.contains("index.html")), is_kept, "{result}");
        }
        let twice = ["index.html", page.to_str().unwrap()].map(|file| json!({ "ops": [{ "sourceHint": { "file": file } }] }));
        assert_eq!(collect_manual_apply_files(&json!({ "entries": twice }), &[], cwd), ["index.html"]);
        // A short text is an edit only on its line, and an edit of another file is none.
        let op = |file: &str, line: usize| [json!({ "originalText": "3", "newText": "4", "sourceHint": { "file": file, "line": line } })];
        let here = format!("{cwd}/a.html");
        let beside = format!("{cwd}/blog/a.html");
        for (file, line, now, is_edit) in [("a.html", 1, "4 a\n3 years", true), ("a.html", 1, "4 a\n4 years", false), ("a.html", 2, "4 a\n3 years", false), ("b.html", 1, "4 a\n3 years", false), (here.as_str(), 1, "4 a\n3 years", true), ("/a.html", 1, "4 a\n3 years", true), (beside.as_str(), 1, "4 a\n3 years", false), ("", 1, "4 a\n3 years", true), ("../a.html", 1, "4 a\n3 years", false)] {
            assert_eq!(is_only_edited(&op(file, line), "a.html", b"3 a\n3 years", now.as_bytes(), cwd), is_edit, "{file} {line} {now}");
        }
        // Line by line: what the user wrote on the line of the edit is kept. A file where only other lines changed is neither written nor kept.
        let ops = arr(entries[0].get("ops"));
        for (before, now, after, is_kept) in [
            (&b"One here\n\xe9\n"[..], &b"One here, and mine\n\xe9\n"[..], &b"One here\n\xe9\n"[..], true),
            (b"One here\n\xe9\n", b"Eins hier\n\xe9\n", b"One here\n\xe9\n", false),
            (b"One here\n\xe9\n", b"One here\n\xe9\nmine\n", b"One here\n\xe9\nmine\n", false),
        ] {
            let mut file = json!({ "file": "index.html", "exists": true });
            file.as_object_mut().unwrap().extend(crate::manual_edits::content_to_keep(before));
            std::fs::write(&page, now).unwrap();
            let files = [file];
            let (rolled, _, kept) = take_edits_back(&files, &files, &[], ops, &json!("t1"), cwd, &env);
            assert_eq!((std::fs::read(&page).unwrap(), rolled.len(), kept.is_some()), (after.to_vec(), usize::from(now != after), is_kept), "{}", String::from_utf8_lossy(now));
            if let Some((place, _)) = kept {
                assert!(std::fs::read_to_string(app.join(place)).unwrap().contains("and mine"));
            }
        }
        // A short text is taken out only on the line of its hint, also where that names the file by its whole path.
        for (hint, after) in [(page.to_str().unwrap().to_string(), "3 a\n3 b\n"), (format!("{cwd}/blog/index.html"), "4 a\n3 b\n")] {
            let ops = [json!({ "originalText": "3", "newText": "4", "sourceHint": { "file": hint, "line": 1 } })];
            let mut file = json!({ "file": "index.html", "exists": true });
            file.as_object_mut().unwrap().extend(crate::manual_edits::content_to_keep(b"3 a\n3 b\n"));
            std::fs::write(&page, "4 a\n3 b\n").unwrap();
            let files = [file];
            take_edits_back(&files, &files, &[], &ops, &json!("t2"), cwd, &env);
            assert_eq!(std::fs::read_to_string(&page).unwrap(), after, "{hint}");
        }
        // The place of a transaction is known also after an apply of another page moved it.
        let id = write_manual_apply_transaction(cwd, &env, &json!("/"), &json!({ "entries": entries })).unwrap()["id"].as_str().unwrap().to_string();
        let moved = set_transaction_aside(cwd, &env).unwrap();
        assert_eq!(keep_manual_apply_transaction(cwd, &env, Some(&id)), Some(moved));
        assert_eq!(keep_manual_apply_transaction(cwd, &env, Some("another")), None);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// Of a transaction that is this machine's, when a link has come in the way since.
    #[test]
    fn a_rollback_writes_only_in_the_project() {
        let (tmp, env) = project("rollback");
        let app = tmp.join("app");
        let cwd = app.to_str().unwrap();
        std::os::unix::fs::symlink("../other", app.join("src")).unwrap();
        std::fs::create_dir(app.join("web")).unwrap();
        let names = ["index.html", "src/index.html", "src/new.html", ".git/hooks/pre-commit", "web/.git"];
        let files = names.map(|file| json!({ "file": file, "exists": true, "content": "theirs" }));
        let transaction = json!({ "version": 1, "id": "t1", "pageUrl": "/", "entryIds": ["e1"], "files": files });
        std::fs::write(manual_apply_transaction_path(cwd, &env), sign(&transaction, cwd, &env)).unwrap();
        let (result, _) = rollback_manual_apply_transaction(cwd, &env, None, "test", false);
        let result = result.unwrap();
        assert_eq!(result["rolledBackFiles"], json!(["index.html"]));
        let refused: Vec<Value> = names[1..].iter().map(|file| json!({ "file": file, "reason": "outside_project" })).collect();
        assert_eq!(result["rollbackFailures"], json!(refused));
        // What could not be written back is still there.
        let kept = std::fs::read_to_string(app.join(result["keptIn"].as_str().unwrap())).unwrap();
        assert!(kept.contains("src/new.html"), "{kept}");
        assert!(!std::path::Path::new(&manual_apply_transaction_path(cwd, &env)).exists());
        // Of the late answer to an apply, too, each file that is not the project's is named.
        let late = rollback_apply_snapshot(&json!({}), &[], &names[1..3].iter().map(|n| json!(n)).collect::<Vec<_>>(), cwd, &env, Some((&[][..], &json!(null))));
        assert_eq!(late["rollbackFailures"], json!(refused[..2]));
        assert!(!app.join("web/.git").exists());
        assert_eq!(std::fs::read_to_string(app.join("index.html")).unwrap(), "theirs", "control");
        assert_eq!(std::fs::read_to_string(tmp.join("other/index.html")).unwrap(), "before");
        assert!(!tmp.join("other/new.html").exists());
        assert!(!app.join(".git/hooks/pre-commit").exists());
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
