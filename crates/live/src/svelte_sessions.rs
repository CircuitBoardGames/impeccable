//! JS: live/svelte-component.mjs, the legacy deferred-accept record the
//! helper server applies at startup (`applyDeferredSvelteComponentAccepts`).
//! The session-directory helpers themselves (manifest lookup, sweeps,
//! publish revisions, compile check) live in `svelte_component`.

use crate::svelte_component::{find_svelte_component_manifest, inline_svelte_component_accept};
use crate::util::{jsp, Env};
use serde_json::{json, Value};

/// JS: deferredAcceptsPath(cwd)
pub fn deferred_accepts_path(cwd: &str, env: &Env) -> String {
    use sha1::{Digest, Sha1};
    let abs = jsp::resolve(cwd, &[]);
    let mut h = Sha1::new();
    h.update(abs.as_bytes());
    let hex: String = h.finalize().iter().map(|b| format!("{:02x}", b)).collect();
    let key: String = hex.chars().take(16).collect();
    jsp::join(&[
        &tmpdir(env),
        "impeccable-live",
        &key,
        "deferred-svelte-component-accepts.json",
    ])
}

/// `os.tmpdir()`
pub fn tmpdir(env: &Env) -> String {
    #[cfg(windows)]
    {
        // Node: TEMP || TMP || (SystemRoot || windir) + '\\temp', then one
        // trailing backslash dropped unless it is a drive root (`C:\`).
        let mut path = ["TEMP", "TMP"]
            .iter()
            .find_map(|k| env.get(*k).filter(|v| !v.is_empty()).cloned())
            .unwrap_or_else(|| {
                let root = env
                    .get("SystemRoot")
                    .or_else(|| env.get("windir"))
                    .cloned()
                    .unwrap_or_default();
                format!("{}\\temp", root)
            });
        if path.len() > 1 && path.ends_with('\\') && !path.ends_with(":\\") {
            path.pop();
        }
        path
    }
    #[cfg(not(windows))]
    {
        for k in ["TMPDIR", "TMP", "TEMP"] {
            if let Some(v) = env.get(k).filter(|v| !v.is_empty()) {
                let t = if v.len() > 1 && v.ends_with('/') {
                    v.trim_end_matches('/').to_string()
                } else {
                    v.clone()
                };
                return t;
            }
        }
        "/tmp".to_string()
    }
}

fn js_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n
            .as_f64()
            .map(impeccable_context::util::js_number_to_string)
            .unwrap_or_default(),
        other => other.to_string(),
    }
}

/// impeccable#46: the deferred file sits under a shared tmpdir, where another local user can plant it or swap its
/// directory. It is trusted only when it and its directory are this user's own and nobody else can write them. It
/// is opened without following a symlink, refused if hard-linked, and read and rewritten only through that handle.
#[cfg(unix)]
fn open_trusted_deferred_file(file: &str) -> Option<std::fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    // SAFETY: geteuid takes no arguments, cannot fail and touches no memory.
    let euid = unsafe { libc::geteuid() };
    let own = |m: &std::fs::Metadata| m.uid() == euid && m.mode() & 0o022 == 0;
    let dir = std::fs::symlink_metadata(jsp::dirname(file)).ok()?;
    if !dir.is_dir() || !own(&dir) {
        return None;
    }
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(file)
        .ok()?;
    let m = f.metadata().ok()?;
    (m.is_file() && own(&m) && m.nlink() == 1).then_some(f)
}

/// Off unix the tmpdir is per-user (Windows `%TEMP%`), so the file is the user's own.
#[cfg(not(unix))]
fn open_trusted_deferred_file(file: &str) -> Option<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(file)
        .ok()
}

/// A variant number as `live accept --variant` takes it: one to three ASCII digits. It becomes `v<N>.svelte`.
fn safe_variant_num(v: &str) -> bool {
    (1..=3).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_digit())
}

/// JS: applyDeferredSvelteComponentAccepts(cwd) -> `{ applied, failed, results }`
pub fn apply_deferred_svelte_component_accepts(cwd: &str, env: &Env) -> Value {
    use std::io::{Read, Seek, Write};
    let file = deferred_accepts_path(cwd, env);
    let mut results: Vec<Value> = Vec::new();
    let Some(mut handle) = open_trusted_deferred_file(&file) else {
        if std::fs::symlink_metadata(&file).is_ok() {
            // Left as it is: a file this user does not own is not this user's to rewrite or remove.
            results.push(json!({ "id": Value::Null, "ok": false,
                "error": "deferred accepts file ignored: not this user's own, writable by others, or a link" }));
        }
        return summarize(results);
    };
    let mut text = String::new();
    let data = handle
        .read_to_string(&mut text)
        .ok()
        .and_then(|_| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_else(|| json!({ "accepts": [] }));
    let pending: Vec<Value> = data
        .get("accepts")
        .and_then(|a| a.as_array())
        .cloned()
        .unwrap_or_default();
    let mut remaining: Vec<Value> = Vec::new();
    for entry in pending {
        let id_val = entry.get("id").cloned().unwrap_or(Value::Null);
        let id = js_str(&id_val);
        // impeccable#46: an id and a variant number each become a path. An entry with an unsafe one is dropped.
        if crate::paths::safe_session_id(&id).is_err() {
            results.push(json!({ "id": id_val, "ok": false, "error": "invalid session id" }));
            continue;
        }
        let variant = js_str(entry.get("variantNum").unwrap_or(&Value::Null));
        if !safe_variant_num(&variant) {
            results.push(json!({ "id": id_val, "ok": false, "error": "invalid variant" }));
            continue;
        }
        // An older version can have left one that it did not check (impeccable#42).
        if let Some(fault) = entry.get("paramValues").filter(|p| p.is_object()).and_then(crate::event_validation::param_values_fault) {
            results.push(json!({ "id": id_val, "ok": false, "error": format!("paramValues {fault}") }));
            continue;
        }
        let manifest = match find_svelte_component_manifest(&id, cwd) {
            Ok(m) => m,
            Err(e) => {
                results.push(json!({ "id": id_val, "ok": false, "error": e }));
                remaining.push(entry);
                continue;
            }
        };
        let Some(manifest) = manifest else {
            results.push(json!({ "id": id_val, "ok": false, "error": "manifest not found" }));
            remaining.push(entry);
            continue;
        };
        let params = entry.get("paramValues").and_then(|p| p.as_object());
        match inline_svelte_component_accept(&manifest, &variant, params, cwd) {
            Ok(result) => {
                let ok = result.get("handled") != Some(&Value::Bool(false));
                results.push(json!({ "id": id_val, "ok": ok, "result": result }));
                if !ok {
                    remaining.push(entry);
                }
            }
            Err(e) => {
                results.push(json!({ "id": id_val, "ok": false, "error": e }));
                remaining.push(entry);
            }
        }
    }
    // Through the checked handle, never by path again: the path can name another file by now. So an emptied file
    // is left in place, not removed by that path. Nothing is written unless the truncate and rewind both worked,
    // or the new list would land after the old one.
    if handle.set_len(0).and_then(|_| handle.rewind()).is_ok() && !remaining.is_empty() {
        let _ = writeln!(
            handle,
            "{}",
            crate::util::json_pretty(&json!({ "accepts": remaining }))
        );
    }
    summarize(results)
}

fn summarize(results: Vec<Value>) -> Value {
    let applied = results
        .iter()
        .filter(|r| r.get("ok") == Some(&Value::Bool(true)))
        .count();
    let failed = results.len() - applied;
    json!({ "applied": applied, "failed": failed, "results": results })
}
