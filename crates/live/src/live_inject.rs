//! JS: live-inject.mjs -> `impeccable live-inject`. Insert / remove / check
//! the live script tag (or framework adapter) named by
//! `.impeccable/live/config.json`.

use crate::config::{page_files, validate_config, LiveConfig};
use crate::gitignore::ensure_live_git_ignores;
use crate::inject::tag_strategy::{
    has_own_tag, holds_only_own_tags, insert_tag, kept_policy, patch_csp_meta, remove_tag, revert_csp_meta, unpatch_tag_file, CSP_MARKER_ATTR,
    MARKER_CLOSE_TEXT, MARKER_OPEN_TEXT,
};
use crate::inject::{
    adapter_apply, adapter_remove, describe_inject_artifacts, framework_ignore_patterns,
    resolve_framework, resolve_source_traits, FrameworkName,
};
use crate::journal::{
    clear_inject_journal, heal_inject_journal, healed_to_value, record_injection,
};
use crate::manifests::read_manifest_at;
use crate::paths::resolve_live_config_path;
use crate::roots::enter_live_root;
use crate::util::{eprintln, exists, json_compact, jsp, println, safe_read, write_file};
use impeccable_common::Io;
use impeccable_context::links::state_link;
use serde_json::{json, Map, Value};

const HELP: &str = "Usage: impeccable live-inject [options]

Insert or remove the live mode script tag in the project's HTML entry point.
Reads configuration from .impeccable/live/config.json.

Modes:
  --port PORT   Insert script tag pointing at http://localhost:PORT/live.js
  --remove      Remove the script tag (if present)
  --check       Print whether .impeccable/live/config.json exists and its content

Output (JSON):
  { ok, file, inserted|removed, config? }";

pub(crate) fn has_framework_config(cwd: &str) -> bool {
    std::fs::read_dir(cwd).is_ok_and(|entries| {
        entries.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            ["svelte.config.", "nuxt.config.", "next.config.", "astro.config.", "app.config.", "remix.config."]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
    })
}

/// Create only the common HTML/Vite config, using the same detectors as the
/// injection and detect-csp verbs. Exclusive creation preserves an existing file.
fn auto_configure(cwd: &str, path: &str) -> bool {
    use std::io::Write;
    // A framework's own config file means its adapter or setup guide decides, even when
    // the framework resolver can't confirm it yet (dependencies not installed, say).
    if has_framework_config(cwd) {
        return false;
    }
    if !std::path::Path::new(&jsp::join(&[cwd, "index.html"])).is_file()
        || !matches!(resolve_framework(cwd, None).map(|r| r.name),
            Some(FrameworkName::ViteGeneric | FrameworkName::StaticHtml))
        || !impeccable_context::detect_csp::detect_csp(cwd)["shape"].is_null()
    {
        return false;
    }
    let Some(content) = safe_read(&jsp::join(&[cwd, "index.html"])) else { return false };
    // Match insert_tag's literal, case-sensitive insertBefore lookup.
    if content.rfind("</body>").is_none() {
        return false;
    }
    let path = std::path::Path::new(path);
    // As for every state file (impeccable#116, #163): a checkout can commit a link that leads the write elsewhere.
    if impeccable_common::git::through_a_link(path) {
        return false;
    }
    let Some(parent) = path.parent() else { return false };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(mut file) = std::fs::OpenOptions::new().write(true).create_new(true).open(path) else {
        return false;
    };
    let config = r#"{"files":["index.html"],"insertBefore":"</body>","commentSyntax":"html","cspChecked":true}"#;
    if file.write_all(config.as_bytes()).is_err() {
        let _ = std::fs::remove_file(path);
        return false;
    }
    true
}

/// The verb entry: `enterLiveRoot()` then `injectCli()`.
pub fn run(args: &[String], io: &mut Io) -> i32 {
    let mut argv: Vec<String> = args.to_vec();
    if let Err(code) = enter_live_root(&mut argv, io) {
        return code;
    }
    inject_cli(&argv, io)
}

/// The answer for a config that is missing or bad. The agent then writes one at `path`. impeccable#116: a checkout can commit
/// a link there, and that write would go to what it leads to, so a link has an answer of its own.
fn no_config(error: &str, message: Option<String>, path: &str) -> Value {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
        let why = message.unwrap_or_else(|| "there is no such file".to_string());
        let text = format!("The live config is a link, and what it leads to cannot be used: {why}. Write nothing at this path: it would go to where the link leads. Tell the user. If the link is theirs, they can correct that file; if not, remove the link itself and then set live mode up.");
        return json!({ "ok": false, "error": "config_is_a_link", "message": text, "path": path });
    }
    match message {
        Some(message) => json!({ "ok": false, "error": error, "message": message, "path": path }),
        None => json!({ "ok": false, "error": error, "path": path }),
    }
}

/// impeccable#146: whether the live config is reached through a link that leads out of the project. It is used, as a link can be on
/// purpose, but nothing of it is quoted, as it can be the file of another project.
pub fn config_is_elsewhere(config_path: &str, cwd: &str, env: &crate::util::Env) -> bool {
    state_link(config_path, &[cwd], env).is_some()
}

/// The entries of the config that name no file of the project, for a result.
pub fn entries_to_show(entries: Vec<String>, elsewhere: bool) -> Vec<String> {
    match entries.is_empty() || !elsewhere {
        true => entries,
        false => vec![NOT_QUOTED.to_string()],
    }
}

const NOT_QUOTED: &str = "(not quoted: the live config is reached through a link that leads out of the project)";

/// What is wrong with the text of the config. Of a link it quotes nothing: that is a file of the user's, and the agent reads this
/// (impeccable#92).
fn not_json(text: &str, path: &str) -> String {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
        return "it is not JSON".to_string();
    }
    crate::json_error::json_parse_error(text).unwrap_or_else(|| "Unexpected end of JSON input".to_string())
}

/// JS: injectCli() against an already-entered cwd.
pub fn inject_cli(args: &[String], io: &mut Io) -> i32 {
    let has = |flag: &str| args.iter().any(|a| a == flag);
    if has("--help") || has("-h") {
        println(io, HELP);
        return 0;
    }
    let cwd = io.cwd.to_string_lossy().into_owned();
    let env = io.env.clone();
    let config_path = resolve_live_config_path(&cwd, &env);

    if has("--check") {
        // Opt-in (`live --auto-config` passes it on): without the flag a missing config
        // is reported exactly as before, and `--check` writes nothing.
        let config_created =
            has("--auto-config") && !exists(&config_path) && auto_configure(&cwd, &config_path);
        if !exists(&config_path) {
            println(io, &json_compact(&no_config("config_missing", None, &config_path)));
            return 0;
        }
        let text = safe_read(&config_path).unwrap_or_default();
        let cfg: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) => {
                let msg = not_json(&text, &config_path);
                println(io, &json_compact(&no_config("config_invalid", Some(msg), &config_path)));
                return 0;
            }
        };
        if let Err(msg) = validate_config(&cfg) {
            println(io, &json_compact(&no_config("config_invalid", Some(msg), &config_path)));
            return 0;
        }
        let mut answer = match config_is_elsewhere(&config_path, &cwd, &env) {
            true => json!({ "ok": true, "config": NOT_QUOTED, "path": config_path }),
            false => json!({ "ok": true, "config": cfg, "path": config_path }),
        };
        if config_created {
            answer["configCreated"] = json!(true);
        }
        println(io, &json_compact(&answer));
        return 0;
    }

    if !exists(&config_path) {
        eprintln(io, &json_compact(&no_config("config_missing", None, &config_path)));
        return 1;
    }
    let text = safe_read(&config_path).unwrap_or_default();
    let cfg: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => {
            // JS: JSON.parse throws out of injectCli (uncaught): stack on stderr, exit 1.
            eprintln(io, &format!("SyntaxError: {}", not_json(&text, &config_path)));
            return 1;
        }
    };
    if let Err(msg) = validate_config(&cfg) {
        eprintln(io, &format!("Error: {}", msg));
        return 1;
    }
    let config = LiveConfig { raw: cfg };
    let (resolved_files, outside) = page_files(&cwd, &config);
    let elsewhere = config_is_elsewhere(&config_path, &cwd, &env);
    let refused = entries_to_show(outside, elsewhere).into_iter().map(outside_project);
    let resolved = resolve_framework(&cwd, Some(&config));
    let is_adapter = resolved.as_ref().map(|r| r.is_adapter()).unwrap_or(false);

    if has("--remove") {
        if let (true, Some(r)) = (is_adapter, resolved.as_ref()) {
            let adapter_result = adapter_remove(r, &cwd);
            let ok = !(adapter_result
                .get("error")
                .map(crate::inject::detect_utils::truthy)
                .unwrap_or(false));
            let (healed, unhealed) = heal_inject_journal(&cwd, &[]);
            let mut results = vec![adapter_result];
            add_refused(&mut results, &unhealed);
            clear_inject_journal(&cwd);
            let mut out = Map::new();
            out.insert("ok".into(), json!(ok));
            out.insert("adapter".into(), json!(r.name.as_str()));
            out.insert("results".into(), Value::Array(results));
            if !healed.is_empty() {
                out.insert("healed".into(), healed_to_value(&healed));
            }
            println(io, &json_compact(&Value::Object(out)));
            return if ok { 0 } else { 1 };
        }
        let mut results: Vec<Value> = refused.collect();
        for rel in &resolved_files {
            let abs = jsp::resolve(&cwd, &[rel]);
            if !exists(&abs) {
                results.push(json!({ "file": if elsewhere { NOT_QUOTED } else { rel }, "error": "file_not_found" }));
                continue;
            }
            let content = match read_page(rel, &abs, false) {
                Ok(content) => content,
                Err(refusal) => {
                    results.push(refusal);
                    continue;
                }
            };
            let detagged = remove_tag(&content);
            let updated = revert_csp_meta(&detagged);
            let mut result = json!({ "file": rel, "removed": false, "note": "no tag present" });
            if updated != content {
                let _ = write_file(&abs, &updated);
                result = json!({ "file": rel, "removed": detagged != content, "cspReverted": updated != detagged });
            }
            results.push(with_csp_note(result, rel, &updated, None));
        }
        let (healed, unhealed) = heal_inject_journal(&cwd, &[]);
        add_refused(&mut results, &unhealed);
        clear_inject_journal(&cwd);
        let mut out = Map::new();
        out.insert("ok".into(), json!(true));
        out.insert("results".into(), Value::Array(results));
        if !healed.is_empty() {
            out.insert("healed".into(), healed_to_value(&healed));
        }
        println(io, &json_compact(&Value::Object(out)));
        return 0;
    }

    // Insert mode: --port required (parseInt of the following arg).
    let port: Option<i64> = args
        .iter()
        .position(|a| a == "--port")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| parse_int_prefix(v));
    let Some(port) = port else {
        eprintln(
            io,
            &json_compact(&json!({ "ok": false, "error": "missing_port" })),
        );
        return 1;
    };
    let mut token: Option<String> = args
        .iter()
        .position(|a| a == "--token")
        .and_then(|i| args.get(i + 1))
        .cloned()
        .filter(|t| !t.is_empty());
    if token.is_none() {
        if let Some(info) = crate::paths::own_server_info(&cwd, &env) {
            let t = info
                .get("token")
                .filter(|v| crate::inject::detect_utils::truthy(v));
            let p = crate::util::js_number(info.get("port"));
            if let (Some(t), Some(p)) = (t, p) {
                if p == port as f64 {
                    token = match t {
                        Value::String(s) => Some(s.clone()),
                        other => Some(other.to_string()),
                    };
                }
            }
        }
    }

    let planned = describe_inject_artifacts(resolved.as_ref(), &resolved_files);
    let keep: Vec<String> = planned
        .iter()
        .filter_map(|a| a.get("path").and_then(|p| p.as_str()).map(String::from))
        .collect();
    let (healed, unhealed) = heal_inject_journal(&cwd, &keep);

    let git_ignore = ensure_live_git_ignores(&cwd, &framework_ignore_patterns(resolved.as_ref()));
    if let Some(m) = read_manifest_at(&cwd, &env) {
        if jsp::resolve(&m.repo_root, &[]) != jsp::resolve(&cwd, &[]) {
            ensure_live_git_ignores(&m.repo_root, &[]);
        }
    }

    if let (true, Some(r)) = (is_adapter, resolved.as_ref()) {
        let adapter_result = adapter_apply(r, &cwd, port, token.as_deref());
        let ok = !(adapter_result
            .get("error")
            .map(crate::inject::detect_utils::truthy)
            .unwrap_or(false));
        if ok {
            record_injection(
                &cwd,
                Some(r.name.as_str()),
                Some(port),
                &[planned, unhealed].concat(),
                std::process::id(),
            );
        }
        let mut out = Map::new();
        out.insert("ok".into(), json!(ok));
        out.insert("port".into(), json!(port));
        out.insert("adapter".into(), json!(r.name.as_str()));
        out.insert("gitIgnore".into(), git_ignore.to_value());
        out.insert("results".into(), json!([adapter_result]));
        if !healed.is_empty() {
            out.insert("healed".into(), healed_to_value(&healed));
        }
        println(io, &json_compact(&Value::Object(out)));
        return if ok { 0 } else { 1 };
    }

    let mut results: Vec<Value> = refused.collect();
    add_refused(&mut results, &unhealed);
    let mut written: Vec<String> = Vec::new();
    for rel in &resolved_files {
        let abs = jsp::resolve(&cwd, &[rel]);
        if !exists(&abs) {
            results.push(json!({ "file": if elsewhere { NOT_QUOTED } else { rel }, "error": "file_not_found" }));
            continue;
        }
        let content = match read_page(rel, &abs, true) {
            Ok(content) => content,
            Err(refusal) => {
                results.push(refusal);
                continue;
            }
        };
        let without_old = revert_csp_meta(&remove_tag(&content));
        let script_attrs = resolve_source_traits(rel).inject_script_attrs;
        let with_tag = insert_tag(
            &without_old,
            config.comment_syntax(),
            config.insert_before(),
            config.insert_after(),
            port,
            token.as_deref(),
            script_attrs,
        );
        if with_tag == without_old {
            let anchor = config
                .insert_before()
                .filter(|a| !a.is_empty())
                .or(config.insert_after())
                .map(|anchor| if elsewhere { NOT_QUOTED } else { anchor });
            results.push(
                json!({ "file": rel, "error": "insertion_point_not_found", "anchor": anchor }),
            );
            continue;
        }
        let updated = patch_csp_meta(&with_tag, port);
        // The checkout chose the file and the anchor: what goes in must come out again to the byte (impeccable#121).
        if !holds_only_own_tags(&updated) || unpatch_tag_file(&updated) != without_old {
            let why = "would not be the same after live mode has taken its tag out again: a mark of live mode stands alone in it, or the anchor does not fit it. Take the mark out, or choose another anchor in the live config";
            results.push(refused_page(rel, "tag_not_removable", why));
            continue;
        }
        let _ = write_file(&abs, &updated);
        written.push(rel.clone());
        let result = json!({ "file": rel, "inserted": true, "cspPatched": updated != with_tag });
        results.push(with_csp_note(result, rel, &updated, Some(port)));
    }
    let any_inserted = !written.is_empty();
    let mut artifacts: Vec<Value> = planned
        .into_iter()
        .filter(|a| {
            a.get("path")
                .and_then(|p| p.as_str())
                .map(|p| written.iter().any(|w| w == p))
                .unwrap_or(false)
        })
        .collect();
    artifacts.extend(unhealed);
    record_injection(
        &cwd,
        resolved.as_ref().map(|r| r.name.as_str()),
        Some(port),
        &artifacts,
        std::process::id(),
    );
    let mut out = Map::new();
    out.insert("ok".into(), json!(any_inserted));
    out.insert("port".into(), json!(port));
    out.insert("gitIgnore".into(), git_ignore.to_value());
    out.insert("results".into(), Value::Array(results));
    if !healed.is_empty() {
        out.insert("healed".into(), healed_to_value(&healed));
    }
    println(io, &json_compact(&Value::Object(out)));
    if any_inserted {
        0
    } else {
        1
    }
}

/// impeccable#121: the text of a page that the config lists, or why live mode leaves the file alone. A checkout commits the
/// list and the anchor, and what is written back is what was read as text: a database lost every byte that is not UTF-8, a
/// `.env` got a script, and notes lost what was between the marks. An older version may have put its tag into a hidden file,
/// so the removal reads one.
fn read_page(rel: &str, abs: &str, insert: bool) -> Result<String, Value> {
    let hidden = |at: &std::path::Path| at.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.'));
    let is_hidden = || hidden(std::path::Path::new(abs)) || std::fs::canonicalize(abs).is_ok_and(|to| hidden(&to));
    let left_alone = |error: &str, why: &str| Err(refused_page(rel, error, why));
    let Ok(bytes) = std::fs::read(abs) else {
        return left_alone("file_not_readable", "cannot be read as a file. Take it out of the live config, or make it readable");
    };
    let content = String::from_utf8_lossy(&bytes);
    let still = |why: &str| match has_own_tag(&content) {
        true => format!("{why}. Live mode's tag is still in it: take out the lines from {MARKER_OPEN_TEXT} to {MARKER_CLOSE_TEXT} by hand"),
        false => why.to_string(),
    };
    if insert && is_hidden() {
        return left_alone("file_is_hidden", &still("is a hidden file, or a link to one, and no page that a browser loads. Take it out of the live config"));
    }
    if std::str::from_utf8(&bytes).is_err() {
        return left_alone("file_not_text", &still("cannot be read as UTF-8 text. Save it as UTF-8, or take it out of the live config"));
    }
    if !holds_only_own_tags(&content) {
        return left_alone("tag_block_changed", &format!(
            "has something of its own between {MARKER_OPEN_TEXT} and {MARKER_CLOSE_TEXT}. Take out live mode's lines by hand and keep the rest"
        ));
    }
    Ok(content.into_owned())
}

/// Says so if the page has a policy of live mode's that was changed since, and so stays as it is. `port` is of an insert.
fn with_csp_note(mut result: Value, rel: &str, content: &str, port: Option<i64>) -> Value {
    if let Some((now, before)) = kept_policy(content) {
        let mut note = format!(
            "The Content-Security-Policy of {rel} was changed after live mode had added to it, so live mode leaves it alone. Before live mode it was `{before}`. To have it as you want it without live mode, make the change in that text, put it in place of the policy, and take out the attribute {CSP_MARKER_ATTR}."
        );
        let allows = |origin: &str| now.split([' ', ';', '\n', '\t']).any(|source| source == origin);
        if let Some(origin) = port.map(|port| format!("http://localhost:{port}")).filter(|origin| !allows(origin)) {
            note += &format!(" It does not allow {origin}, so the browser blocks live mode on this page until then.");
        }
        result["cspNote"] = json!(crate::instructions::one_line(&note));
    }
    result
}

fn refused_page(rel: &str, error: &str, why: &str) -> Value {
    json!({ "file": rel, "error": error, "hint": crate::instructions::one_line(&format!("Not changed: {rel} {why}.")) })
}

fn outside_project(file: String) -> Value {
    json!({ "file": file, "error": "file_outside_project" })
}

/// The pages that only the inject journal knows, less those that the list has named already.
fn add_refused(results: &mut Vec<Value>, records: &[Value]) {
    for result in records.iter().filter_map(|r| r["path"].as_str()).map(|path| outside_project(path.to_string())) {
        if !results.contains(&result) {
            results.push(result);
        }
    }
}

/// JS: parseInt(v, 10) → finite number or None.
fn parse_int_prefix(v: &str) -> Option<i64> {
    let f = impeccable_core::js::parse_int(v, 10);
    if f.is_finite() {
        Some(f as i64)
    } else {
        None
    }
}
