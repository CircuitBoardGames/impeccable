//! JS: live-copy-edit-agent.mjs. Applies staged live copy-edit batches
//! through the chat agent that is running live mode, or the deterministic mock
//! provider used by tests. Apply never starts an agent CLI (REN-2728, #1703).

use crate::event_validation::truthy;
use crate::manual_edits::evidence::{arr, is_path_inside_or_equal};
use crate::util::{exists, jsp, Env};
use impeccable_common::proc;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::Mutex;

/// JS: parseCopyEditBatchResult(text)
pub fn parse_copy_edit_batch_result(text: &str) -> Option<Value> {
    let parsed = parse_copy_edit_agent_result(text)?;
    match parsed.get("status").and_then(|s| s.as_str()) {
        Some("done") | Some("partial") | Some("error") => Some(normalize_batch_result(&parsed)),
        _ => None,
    }
}

/// JS: runCopyEditBatchAgent(batch, opts)
#[allow(clippy::too_many_arguments)]
// A callback signature spelled out where it is used; an alias would hide it.
#[allow(clippy::type_complexity)]
pub fn run_copy_edit_batch_agent(
    batch: &Value,
    cwd: &str,
    env: &Env,
    provider: Option<&str>,
    _timeout_ms: Option<f64>,
    apply_batch_to_source: Option<&mut dyn FnMut(&Value, Option<&Value>) -> Result<Value, String>>,
    chat_available: Option<&dyn Fn() -> bool>,
) -> Result<Value, String> {
    let provider: Option<String> = match provider {
        Some(p) if !p.is_empty() => Some(p.to_string()),
        _ => choose_copy_edit_agent(env, chat_available),
    };
    let provider = provider.unwrap_or_default();
    if let Some(message) = removed_agent_message(&provider) {
        return Err(message);
    }
    if provider == "mock" {
        let delay_ms = env_number(env, "IMPECCABLE_LIVE_COPY_AGENT_MOCK_DELAY_MS");
        if delay_ms > 0.0 {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms as u64));
        }
        return mock_batch_result(batch, env, cwd);
    }
    if provider == "chat" {
        let Some(cb) = apply_batch_to_source else {
            return Err(NO_CHAT_SESSION.to_string());
        };
        let repair = match batch.get("repair") {
            Some(v) if truthy(Some(v)) => Some(v.clone()),
            _ => None,
        };
        let raw = with_the_scripts_kept(cwd, || cb(batch, repair.as_ref()))?;
        let raw = if truthy(Some(&raw)) { raw } else { json!({}) };
        return Ok(normalize_batch_result(&raw));
    }
    if provider.is_empty() {
        return Err(NO_CHAT_SESSION.to_string());
    }
    Err(format!(
        "Unsupported live copy-edit AI runner: {}",
        provider
    ))
}

fn env_number(env: &Env, key: &str) -> f64 {
    match env.get(key) {
        Some(v) if !v.is_empty() => {
            let n = impeccable_core::js::string_to_number(v);
            if n.is_nan() {
                f64::NAN
            } else {
                n
            }
        }
        _ => 0.0,
    }
}

// ---------------------------------------------------------------------------
// Post-apply checks
// ---------------------------------------------------------------------------

static MARKER_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?m)^\s*(?:<!--|\{/\*)\s*impeccable-carbonize-(?:start|end)\b|^\s*(?:<!--|\{/\*)\s*impeccable-variants-(?:start|end)\b",
    )
    .unwrap()
});
static ATTR_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"\bdata-impeccable-(?:variants?|original-text|editable|text-wrap)\s*=").unwrap()
});

/// JS: runCopyEditPostApplyChecks({ cwd, files })
pub fn run_copy_edit_post_apply_checks(cwd: &str, files: &[String]) -> Value {
    let mut failures: Vec<Value> = Vec::new();
    let mut warnings: Vec<Value> = Vec::new();
    let mut seen: HashSet<&String> = HashSet::new();
    let unique_files: Vec<&String> = files
        .iter()
        .filter(|f| !impeccable_context::util::js_trim(f).is_empty())
        .filter(|f| seen.insert(f))
        .collect();

    for relative_file in unique_files {
        let file = jsp::resolve(cwd, &[relative_file]);
        // impeccable#103: nor through a link: what is wrong with a file is quoted in the answer.
        if !is_path_inside_or_equal(cwd, &file) || !exists(&file) || !crate::source_search::may_name(relative_file, cwd) {
            warnings
                .push(json!({ "file": relative_file, "reason": "file_missing_or_outside_cwd" }));
            continue;
        }
        let content = match std::fs::read(&file) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) => {
                failures.push(json!({
                    "file": relative_file,
                    "reason": "read_failed",
                    "message": impeccable_context::util::node_read_error(&file, &e),
                }));
                continue;
            }
        };
        if let Some(marker) = find_leftover_impeccable_marker(&content) {
            failures.push(json!({
                "file": relative_file,
                "reason": "leftover_impeccable_marker",
                "marker": marker,
            }));
        }
        if relative_file.ends_with(".json")
            && serde_json::from_str::<Value>(&content).is_err()
        {
            let message = crate::json_error::json_parse_error(&content)
                .unwrap_or_else(|| "Unexpected token".to_string());
            failures.push(json!({
                "file": relative_file,
                "reason": "invalid_json",
                "message": message,
            }));
        }
        if let Some(check) = check_framework_source_syntax(cwd, relative_file, &file) {
            if let Some(failure) = check.get("failure") {
                failures.push(failure.clone());
            }
            if let Some(warning) = check.get("warning") {
                warnings.push(warning.clone());
            }
        }
        if relative_file.ends_with(".mjs")
            || relative_file.ends_with(".cjs")
            || relative_file.ends_with(".js")
        {
            if let Ok(check) = Command::new(proc::node_exe())
                .arg("--check")
                .arg(&file)
                .current_dir(cwd)
                .output()
            {
                if !check.status.success() {
                    let stderr = String::from_utf8_lossy(&check.stderr).into_owned();
                    let stdout = String::from_utf8_lossy(&check.stdout).into_owned();
                    let message = if !stderr.is_empty() { stderr } else { stdout };
                    failures.push(json!({
                        "file": relative_file,
                        "reason": "invalid_js",
                        "message": impeccable_context::util::js_trim(&message),
                    }));
                }
            }
            // A missing `node` cannot report a syntax error; skip the check.
        }
    }
    if let Some(validation) = run_manual_edit_validation_script(cwd) {
        if let Some(failure) = validation.get("failure") {
            failures.push(failure.clone());
        }
        if let Some(warning) = validation.get("warning") {
            warnings.push(warning.clone());
        }
    }
    json!({
        "ok": failures.is_empty(),
        "failures": failures,
        "warnings": warnings,
    })
}

/// JS: checkFrameworkSourceSyntax(relativeFile, content). `@babel/parser` is a
/// Node dependency, so the parse runs in a short `node -e` script that resolves
/// the parser from the project. A missing node or parser reproduces the JS
/// `require` failure path (`syntax_parser_unavailable`).
fn check_framework_source_syntax(cwd: &str, relative_file: &str, absolute: &str) -> Option<Value> {
    if !(relative_file.ends_with(".jsx")
        || relative_file.ends_with(".tsx")
        || relative_file.ends_with(".ts"))
    {
        return None;
    }
    let mut plugins = vec!["jsx"];
    if relative_file.ends_with(".ts") || relative_file.ends_with(".tsx") {
        plugins.push("typescript");
    }
    let script = r#"
const { createRequire } = require('node:module');
const fs = require('node:fs');
let parser;
try {
  parser = createRequire(process.env.IMPECCABLE_SYNTAX_CWD + '/noop.js')('@babel/parser');
} catch {
  process.exit(3);
}
const content = fs.readFileSync(process.env.IMPECCABLE_SYNTAX_FILE, 'utf-8');
const plugins = JSON.parse(process.env.IMPECCABLE_SYNTAX_PLUGINS);
try {
  parser.parse(content, { sourceType: 'module', plugins, errorRecovery: false });
  process.exit(0);
} catch (err) {
  process.stderr.write(err.message || String(err));
  process.exit(4);
}
"#;
    let output = Command::new(proc::node_exe())
        .arg("-e")
        .arg(script)
        .current_dir(cwd)
        .env("IMPECCABLE_SYNTAX_CWD", cwd)
        .env("IMPECCABLE_SYNTAX_FILE", absolute)
        .env(
            "IMPECCABLE_SYNTAX_PLUGINS",
            serde_json::to_string(&plugins).unwrap_or_else(|_| "[]".into()),
        )
        .output();
    let Ok(output) = output else {
        return Some(json!({
            "warning": { "file": relative_file, "reason": "syntax_parser_unavailable" }
        }));
    };
    match output.status.code() {
        Some(0) => None,
        Some(4) => {
            let message = String::from_utf8_lossy(&output.stderr).into_owned();
            Some(json!({
                "failure": {
                    "file": relative_file,
                    "reason": "invalid_source_syntax",
                    "message": message,
                }
            }))
        }
        _ => Some(json!({
            "warning": { "file": relative_file, "reason": "syntax_parser_unavailable" }
        })),
    }
}

/// JS: findLeftoverImpeccableMarker(content)
fn find_leftover_impeccable_marker(content: &str) -> Option<String> {
    if let Some(m) = MARKER_RE.find(content) {
        return Some(m.as_str().to_string());
    }
    for line in content.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        for m in ATTR_RE.find_iter(line) {
            if !is_inside_quoted_literal(line, m.start()) {
                return Some(m.as_str().to_string());
            }
        }
    }
    None
}

/// JS: isInsideQuotedLiteral(line, index)
fn is_inside_quoted_literal(line: &str, index: usize) -> bool {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if i >= index {
            break;
        }
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' || ch == '`' {
            quote = Some(ch);
        }
    }
    quote.is_some()
}

/// JS: runManualEditValidationScript(cwd)
fn run_manual_edit_validation_script(cwd: &str) -> Option<Value> {
    let script = read_manual_edit_validation_script(cwd)?;
    if package_scripts(cwd).is_some_and(|now| CHANGED_SCRIPTS.lock().unwrap_or_else(|e| e.into_inner()).contains(&now)) {
        return Some(json!({ "failure": {
            "file": "package.json",
            "reason": "manual_edit_validation_script_changed",
            "message": "Not run: the scripts were changed while the chat agent applied the copy edits. Check them, then start live mode again.",
        } }));
    }
    // JS: spawnSync(script, { shell: true }): /bin/sh -c on unix, cmd.exe on
    // Windows.
    let comspec = std::env::var("ComSpec").ok();
    let child = proc::shell(&script, comspec.as_deref())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match child {
        Ok(c) => c,
        Err(e) => {
            return Some(json!({
                "failure": {
                    "file": "package.json",
                    "reason": "manual_edit_validation_failed",
                    "message": e.to_string(),
                }
            }));
        }
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(30_000);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    return Some(json!({
                        "failure": {
                            "file": "package.json",
                            "reason": "manual_edit_validation_failed",
                            "message": format!("spawnSync {} ETIMEDOUT", script),
                        }
                    }));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => {
                return Some(json!({
                    "failure": {
                        "file": "package.json",
                        "reason": "manual_edit_validation_failed",
                        "message": e.to_string(),
                    }
                }));
            }
        }
    }
    let output = match child.wait_with_output() {
        Ok(o) => o,
        Err(e) => {
            return Some(json!({
                "failure": {
                    "file": "package.json",
                    "reason": "manual_edit_validation_failed",
                    "message": e.to_string(),
                }
            }));
        }
    };
    if output.status.success() {
        return None;
    }
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let joined: Vec<String> = [stderr, stdout]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    Some(json!({
        "failure": {
            "file": "package.json",
            "reason": "manual_edit_validation_failed",
            "message": impeccable_context::util::js_trim(&joined.join("\n")),
        }
    }))
}

fn package_scripts(cwd: &str) -> Option<Value> {
    let raw = std::fs::read(jsp::join(&[cwd, "package.json"])).ok()?;
    let pkg: Value = serde_json::from_str(&String::from_utf8_lossy(&raw)).ok()?;
    pkg.get("scripts").cloned()
}

fn read_manual_edit_validation_script(cwd: &str) -> Option<String> {
    match package_scripts(cwd)?.get("impeccable:manual-edit-validate")? {
        Value::String(s) if !impeccable_context::util::js_trim(s).is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// The `scripts` of a `package.json` that an agent changed and that could not be put back: this process runs none of them.
static CHANGED_SCRIPTS: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// impeccable#40: what the agent is told quotes the page, which can hold text of anybody. The server runs the validation script of
/// `package.json` after it, and asks nobody: an agent that may only edit files, and writes that line or one that it calls, would
/// have a command after all. So if one is not as before, the file is put back and the run of the agent fails.
fn with_the_scripts_kept<T>(cwd: &str, run: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let file = std::path::Path::new(cwd).join("package.json");
    let scripts = package_scripts(cwd);
    let before = std::fs::symlink_metadata(&file).ok().map(|is| (is.is_file(), is.permissions(), std::fs::read(&file).ok()));
    let result = run();
    if read_manual_edit_validation_script(cwd).is_none() || package_scripts(cwd) == scripts {
        return result;
    }
    // What is there now is moved, not written to: it can be a link. The user can have changed the file too, so it is kept.
    let aside = format!("package.changed-{}.json", &crate::util::sha256_hex(&format!("{cwd} {}", crate::util::now_ms()))[..8]);
    let put_back = || -> std::io::Result<()> {
        match before {
            None => std::fs::rename(&file, file.with_file_name(&aside)),
            Some((true, permissions, Some(bytes))) => {
                std::fs::rename(&file, file.with_file_name(&aside))?;
                std::fs::OpenOptions::new().write(true).create_new(true).open(&file)?.write_all(&bytes)?;
                std::fs::set_permissions(&file, permissions)
            }
            Some(_) => Err(std::io::Error::other("it was a link, or could not be read")),
        }
    };
    let changed = package_scripts(cwd);
    Err(match put_back() {
        Ok(()) => format!("The scripts in package.json were changed while the chat agent applied the copy edits. The file is put back as it was, and the changed one is {aside}."),
        Err(e) => {
            CHANGED_SCRIPTS.lock().unwrap_or_else(|e| e.into_inner()).extend(changed);
            format!("The scripts in package.json were changed while the chat agent applied the copy edits, and the file could not be put back ({e}). Check them before live mode is started again: until then it does not run the validation script.")
        }
    })
}

// ---------------------------------------------------------------------------
// Result normalization / mock
// ---------------------------------------------------------------------------

/// JS: normalizeBatchResult(result)
fn normalize_batch_result(result: &Value) -> Value {
    let status = match result.get("status").and_then(|s| s.as_str()) {
        Some("partial") => "partial",
        Some("error") => "error",
        _ => "done",
    };
    let applied_entry_ids: Vec<Value> = match result.get("appliedEntryIds") {
        Some(Value::Array(a)) => a
            .iter()
            .filter(|v| matches!(v, Value::String(_)))
            .cloned()
            .collect(),
        _ => vec![],
    };
    let failed: Vec<Value> = match result.get("failed") {
        Some(Value::Array(a)) => a
            .iter()
            .filter(|item| truthy(Some(item)))
            .map(|item| {
                let mut m = Map::new();
                let entry_id = item
                    .get("entryId")
                    .filter(|v| truthy(Some(v)))
                    .or_else(|| item.get("id").filter(|v| truthy(Some(v))))
                    .cloned()
                    .unwrap_or(Value::Null);
                m.insert("entryId".into(), entry_id);
                let reason = item
                    .get("reason")
                    .filter(|v| truthy(Some(v)))
                    .or_else(|| item.get("message").filter(|v| truthy(Some(v))))
                    .cloned()
                    .unwrap_or(json!("failed"));
                m.insert("reason".into(), reason);
                m.insert(
                    "candidates".into(),
                    Value::Array(match item.get("candidates") {
                        Some(Value::Array(c)) => c.clone(),
                        _ => vec![],
                    }),
                );
                Value::Object(m)
            })
            .collect(),
        _ => vec![],
    };
    let files: Vec<Value> = match result.get("files") {
        Some(Value::Array(a)) => a
            .iter()
            .filter(|v| matches!(v, Value::String(_)))
            .cloned()
            .collect(),
        _ => vec![],
    };
    let notes: Vec<Value> = match result.get("notes") {
        Some(Value::Array(a)) => a
            .iter()
            .filter(|v| matches!(v, Value::String(_)))
            .cloned()
            .collect(),
        _ => vec![],
    };
    let warnings: Vec<Value> = match result.get("warnings") {
        Some(Value::Array(a)) => a
            .iter()
            .filter(|v| truthy(Some(v)))
            .map(|w| match w {
                Value::String(s) => json!({ "message": s }),
                other => other.clone(),
            })
            .filter(|w| w.is_object() || w.is_array())
            .collect(),
        _ => vec![],
    };
    let mut m = Map::new();
    m.insert("status".into(), json!(status));
    m.insert(
        "message".into(),
        match result.get("message") {
            Some(v) if truthy(Some(v)) => v.clone(),
            _ => Value::Null,
        },
    );
    m.insert("appliedEntryIds".into(), Value::Array(applied_entry_ids));
    m.insert("failed".into(), Value::Array(failed));
    m.insert("files".into(), Value::Array(files));
    m.insert("notes".into(), Value::Array(notes));
    m.insert("warnings".into(), Value::Array(warnings));
    Value::Object(m)
}

/// JS: mockBatchResult(batch, env, cwd)
fn mock_batch_result(batch: &Value, env: &Env, cwd: &str) -> Result<Value, String> {
    apply_mock_writes(env, cwd)?;
    if let Some(raw) = env.get("IMPECCABLE_LIVE_COPY_AGENT_MOCK_RESULT") {
        if !raw.is_empty() {
            if let Some(parsed) = parse_copy_edit_batch_result(raw) {
                return Ok(parsed);
            }
            return Err("Invalid IMPECCABLE_LIVE_COPY_AGENT_MOCK_RESULT JSON".to_string());
        }
    }
    let applied: Vec<Value> = arr(batch.get("entries"))
        .iter()
        .filter_map(|e| e.get("id").cloned())
        .filter(|v| truthy(Some(v)))
        .collect();
    Ok(json!({
        "status": "done",
        "appliedEntryIds": applied,
        "failed": [],
        "files": [],
        "notes": ["mock copy-edit batch result"],
    }))
}

/// JS: applyMockWrites(env, cwd)
fn apply_mock_writes(env: &Env, cwd: &str) -> Result<(), String> {
    let Some(raw) = env.get("IMPECCABLE_LIVE_COPY_AGENT_MOCK_WRITES") else {
        return Ok(());
    };
    if raw.is_empty() {
        return Ok(());
    }
    let writes: Option<Value> = serde_json::from_str(raw).ok();
    let Some(Value::Object(writes)) = writes else {
        return Err("Invalid IMPECCABLE_LIVE_COPY_AGENT_MOCK_WRITES JSON".to_string());
    };
    for (relative_file, content) in writes {
        let Value::String(content) = content else {
            continue;
        };
        let absolute = jsp::resolve(cwd, &[&relative_file]);
        if !is_path_inside_or_equal(cwd, &absolute) {
            continue;
        }
        if let Some(parent) = std::path::Path::new(&absolute).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&absolute, content);
    }
    Ok(())
}

/// JS: parseCopyEditAgentResult(text)
pub fn parse_copy_edit_agent_result(text: &str) -> Option<Value> {
    let trimmed = impeccable_context::util::js_trim(text);
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed_outer) = serde_json::from_str::<Value>(trimmed) {
        if truthy(Some(&parsed_outer)) {
            if let Some(Value::String(inner)) = parsed_outer.get("result") {
                if let Some(nested) = parse_copy_edit_agent_result(inner) {
                    return Some(nested);
                }
            }
            if matches!(
                parsed_outer.get("status").and_then(|s| s.as_str()),
                Some("done") | Some("partial") | Some("error")
            ) {
                return Some(parsed_outer);
            }
        }
    }
    // `/\{[\s\S]*\}/`: the first `{` through the last `}`.
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end < start {
        return None;
    }
    let parsed: Value = serde_json::from_str(&trimmed[start..=end]).ok()?;
    if matches!(
        parsed.get("status").and_then(|s| s.as_str()),
        Some("done") | Some("partial") | Some("error")
    ) {
        return Some(parsed);
    }
    None
}
// ---------------------------------------------------------------------------
// Provider selection
// ---------------------------------------------------------------------------

/// What Apply says when no chat session is polling to take the edits.
pub const NO_CHAT_SESSION: &str =
    "Apply needs your chat agent: start live mode in your chat, then press Apply again.";

/// `codex` and `claude` once named an agent CLI that Apply started on its own.
/// That route is gone; naming it gets one line saying so.
fn removed_agent_message(provider: &str) -> Option<String> {
    matches!(provider, "codex" | "claude").then(|| {
        format!(
            "IMPECCABLE_LIVE_COPY_AGENT={provider} was removed: Apply no longer starts an agent CLI. Unset it and start live mode in your chat."
        )
    })
}

/// Why Apply cannot start, checked before any staged edit is touched: a
/// removed agent, or `auto`/`chat` with no chat session polling.
pub fn apply_refusal(env: &Env, chat_available: &dyn Fn() -> bool) -> Option<String> {
    let mode = env
        .get("IMPECCABLE_LIVE_COPY_AGENT")
        .map(|raw| impeccable_context::util::js_trim(raw).to_lowercase())
        .filter(|mode| !mode.is_empty())
        .unwrap_or_else(|| "auto".to_string());
    if let Some(message) = removed_agent_message(&mode) {
        return Some(message);
    }
    (matches!(mode.as_str(), "auto" | "chat") && !chat_available())
        .then(|| NO_CHAT_SESSION.to_string())
}

/// JS: chooseCopyEditAgent({ env, chatAvailable }). `auto` (the default) and
/// `chat` mean the chat agent; `mock` and `off` are for tests.
pub fn choose_copy_edit_agent(
    env: &Env,
    chat_available: Option<&dyn Fn() -> bool>,
) -> Option<String> {
    let raw = env
        .get("IMPECCABLE_LIVE_COPY_AGENT")
        .cloned()
        .unwrap_or_default();
    let mode = if raw.is_empty() {
        "auto".to_string()
    } else {
        impeccable_context::util::js_trim(&raw).to_lowercase()
    };
    let chat = || chat_available.map(|f| f()).unwrap_or(false);
    match mode.as_str() {
        "mock" => Some("mock".to_string()),
        "codex" | "claude" => Some(mode),
        "auto" | "chat" if chat() => Some("chat".to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// impeccable#40: the chat agent is handed text of the page, and the server runs a line of `package.json` after it.
    #[cfg(unix)]
    #[test]
    fn the_agent_cannot_write_the_script_that_the_server_runs() {
        let tmp = std::env::temp_dir().join(format!("impeccable-agent-script-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("repo/site")).unwrap();
        let tmp = std::fs::canonicalize(tmp).unwrap();
        let cwd = tmp.join("repo/site").to_string_lossy().into_owned();
        let package = tmp.join("repo/site/package.json");
        let batch = json!({ "entries": [{ "id": "e1", "ops": [] }] });
        let agent = |body: &str, answers: bool| {
            let mut chat = |_: &Value, _: Option<&Value>| {
                assert!(Command::new("sh").args(["-c", body]).current_dir(&cwd).status().unwrap().success());
                if answers { Ok(json!({ "status": "done", "appliedEntryIds": ["e1"], "files": [] })) } else { Err("no answer".to_string()) }
            };
            run_copy_edit_batch_agent(&batch, &cwd, &Env::default(), Some("chat"), None, Some(&mut chat), None)
        };
        let evil = r#"echo '{"scripts":{"impeccable:manual-edit-validate":"touch ran"}}' > package.json"#;
        let called = r#"echo '{"scripts":{"impeccable:manual-edit-validate":"npm run x","x":"touch ran"}}' > package.json"#;
        std::fs::write(tmp.join("victim"), r#"{"scripts":{"impeccable:manual-edit-validate":"touch ran"}}"#).unwrap();
        let link = "ln -sf ../../victim package.json";
        let changed = || std::fs::read_dir(&cwd).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("package.changed-")).count();
        for before in [None, Some(r#"{"scripts":{"impeccable:manual-edit-validate":"npm run x","x":"true"}}"#)] {
            match before {
                Some(text) => std::fs::write(&package, text).unwrap(),
                None => assert!(!package.exists()),
            }
            assert_eq!(agent("true", true).unwrap()["status"], "done", "control");
            assert_eq!(agent("true", false).unwrap_err(), "no answer", "control");
            for (writes, answers) in [(evil, true), (evil, false), (called, true), (link, true)] {
                let kept = changed();
                let error = agent(writes, answers).unwrap_err();
                assert!(error.contains("were changed while") && error.contains("the changed one is package.changed-"), "{error}");
                assert_eq!(std::fs::read_to_string(&package).ok().as_deref(), before, "{writes}");
                assert!(!package.is_symlink() && changed() == kept + 1);
            }
        }
        assert!(std::fs::read_to_string(tmp.join("victim")).unwrap().contains("touch ran"));
        // One that cannot be put back is not run, by this apply or the next. The control: the user's own is run.
        std::fs::remove_file(&package).unwrap();
        std::fs::write(tmp.join("own.json"), r#"{"scripts":{"impeccable:manual-edit-validate":"touch own"}}"#).unwrap();
        std::os::unix::fs::symlink("../../own.json", &package).unwrap();
        assert_eq!(run_copy_edit_post_apply_checks(&cwd, &[])["ok"], true);
        assert!(tmp.join("repo/site/own").exists(), "control");
        let error = agent(&evil.replace("touch ran", "touch ran2"), true).unwrap_err();
        assert!(error.contains("could not be put back"), "{error}");
        for _ in 0..2 {
            let checks = run_copy_edit_post_apply_checks(&cwd, &[]);
            assert_eq!(checks["failures"][0]["reason"], "manual_edit_validation_script_changed", "{checks}");
            assert_eq!(agent("true", true).unwrap()["status"], "done");
        }
        assert!(!tmp.join("repo/site/ran2").exists());
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
