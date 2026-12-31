//! JS: live/generation-preflight.mjs, the pure half. The server (part 3)
//! runs `live-wrap` / `live-insert --defer-source-write` when it leases a
//! generate event; the argv it builds, the target signature that keys the
//! source-resolution cache, and the error compaction are shared model and
//! live here so the wrap/insert verbs (part 2) and the server agree.

use serde_json::{json, Map, Value};

/// JS: normalizeTarget(target)
#[derive(Debug, Clone, Default)]
pub struct Target {
    pub element_id: Option<String>,
    pub classes: Option<String>,
    pub tag: Option<String>,
    pub text: Option<String>,
    /// insert mode only
    pub position: Option<String>,
}

fn s(v: Option<&Value>) -> Option<String> {
    match v {
        Some(Value::String(x)) if !x.is_empty() => Some(x.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(true)) => Some("true".to_string()),
        _ => None,
    }
}

/// An element's text as the verbs compare it: whitespace collapsed first, and then the first 80 characters. The other way round, the
/// indentation of the source took up most of the 80, and two siblings looked the same (impeccable#100).
pub fn locator_text(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect()
}

fn normalize_target(target: &Map<String, Value>) -> Target {
    let classes = match target.get("classes") {
        Some(Value::Array(a)) => a
            .iter()
            .map(|c| match c {
                Value::String(x) => x.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            })
            .collect::<Vec<_>>()
            .join(" "),
        Some(Value::String(x)) => x.trim().to_string(),
        _ => String::new(),
    };
    let text = match target.get("textContent") {
        Some(Value::String(t)) => locator_text(t),
        _ => String::new(),
    };
    Target {
        element_id: s(target.get("id")).or_else(|| s(target.get("elementId"))),
        classes: if classes.is_empty() {
            None
        } else {
            Some(classes)
        },
        tag: s(target.get("tagName")).or_else(|| s(target.get("tag"))),
        text: if text.is_empty() { None } else { Some(text) },
        position: None,
    }
}

fn empty() -> Map<String, Value> {
    Map::new()
}

/// JS: replaceTarget / insertTarget
pub fn event_target(event: &Map<String, Value>) -> (bool, Target) {
    let is_insert = event.get("mode").and_then(|m| m.as_str()) == Some("insert");
    if is_insert {
        let insert = event.get("insert").and_then(|i| i.as_object());
        let anchor = insert
            .and_then(|i| i.get("anchor"))
            .and_then(|a| a.as_object())
            .cloned()
            .unwrap_or_else(empty);
        let mut t = normalize_target(&anchor);
        t.position = Some(
            if insert
                .and_then(|i| i.get("position"))
                .and_then(|p| p.as_str())
                == Some("before")
            {
                "before"
            } else {
                "after"
            }
            .to_string(),
        );
        (true, t)
    } else {
        let el = event
            .get("element")
            .and_then(|e| e.as_object())
            .cloned()
            .unwrap_or_else(empty);
        (false, normalize_target(&el))
    }
}

/// JS: targetSignature(event): the cache key, as its JSON string.
pub fn target_signature(event: &Map<String, Value>) -> String {
    let (is_insert, t) = event_target(event);
    let page_url = match event.get("pageUrl") {
        Some(v) if crate::inject::detect_utils::truthy(v) => v.clone(),
        _ => Value::Null,
    };
    serde_json::to_string(&json!({
        "mode": if is_insert { "insert" } else { "replace" },
        "position": if is_insert { t.position.clone().map(Value::String).unwrap_or(Value::Null) } else { Value::Null },
        "elementId": t.element_id.clone().map(Value::String).unwrap_or(Value::Null),
        "classes": t.classes.clone().map(Value::String).unwrap_or(Value::Null),
        "tag": t.tag.clone().map(Value::String).unwrap_or(Value::Null),
        "text": t.text.clone().map(Value::String).unwrap_or(Value::Null),
        "pageUrl": page_url,
    }))
    .unwrap_or_default()
}

/// A built preflight command: the verb (`live-wrap` | `live-insert`), its
/// args, mode, and cache signature.
#[derive(Debug, Clone)]
pub struct PreflightCommand {
    pub verb: &'static str,
    pub args: Vec<String>,
    pub mode: &'static str,
    pub signature: String,
}

/// JS: buildGenerationPreflight(event, scriptsDir, { cache }). None when the
/// event is not a generate with an id, or carries no id, classes, or tag
/// (`insufficient_locator`).
pub fn build_generation_preflight(
    event: &Map<String, Value>,
    cached_file: Option<&str>,
) -> Option<PreflightCommand> {
    if event.get("type").and_then(|t| t.as_str()) != Some("generate") {
        return None;
    }
    let id = event
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;
    let (is_insert, target) = event_target(event);
    if target.element_id.is_none() && target.classes.is_none() && target.tag.is_none() {
        return None;
    }
    let count = match event.get("count") {
        Some(v) if crate::inject::detect_utils::truthy(v) => match v {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        },
        _ => "3".to_string(),
    };
    let mut args = vec![
        "--id".to_string(),
        id.to_string(),
        "--count".to_string(),
        count,
        "--defer-source-write".to_string(),
    ];
    if is_insert {
        args.push("--position".to_string());
        args.push(
            target
                .position
                .clone()
                .unwrap_or_else(|| "after".to_string()),
        );
    }
    // impeccable#45: one argument each. The verbs find `--file=` and `--target=` anywhere in their arguments, so a value
    // passed on its own that looks like a flag chose the file or the project.
    let mut push = |flag: &str, value: &str| args.push(format!("{}={}", flag, value));
    if let Some(v) = &target.element_id {
        push("--element-id", v);
    }
    if let Some(v) = &target.classes {
        push("--classes", v);
    }
    if let Some(v) = &target.tag {
        push("--tag", v);
    }
    if let Some(v) = &target.text {
        push("--text", v);
    }
    if !is_insert {
        if let Some(u) = event
            .get("pageUrl")
            .filter(|v| crate::inject::detect_utils::truthy(v))
        {
            match u {
                Value::String(s) => push("--page-url", s),
                other => push("--page-url", &other.to_string()),
            }
        }
    }
    if let Some(f) = cached_file {
        push("--file", f);
    }
    Some(PreflightCommand {
        verb: if is_insert {
            "live-insert"
        } else {
            "live-wrap"
        },
        args,
        mode: if is_insert { "insert" } else { "replace" },
        signature: target_signature(event),
    })
}

/// impeccable#91: the code of a failed preflight. Its text repeats the locator, and the agent reads it as the tool's
/// own words, so for an event read from a journal only the code is kept. The text may be cut (`compact_error`).
pub fn error_code(error: &str) -> &'static str {
    [
        "element_ambiguous",
        "element_not_found",
        "element_not_in_source",
        "element_unclosed",
        "file_is_generated",
        "manual_edit_buffer_apply_failed",
        "missing_page_url_with_pending_edits",
        "session_wrapper_exists",
        "session_wrapper_unclear",
    ]
    .into_iter()
    .find(|code| error.starts_with(&format!("{{\"error\":\"{}\"", code)))
    .unwrap_or("preflight_failed")
}

/// JS: compactError(error): last non-empty stderr line, else the message,
/// else `preflight failed`, capped at 500 chars.
pub fn compact_error(stderr: &str, message: Option<&str>) -> String {
    let last = stderr
        .trim()
        .split('\n')
        .rfind(|l| !l.is_empty())
        .map(String::from);
    let msg = last
        .or_else(|| message.map(String::from))
        .unwrap_or_else(|| "preflight failed".to_string());
    msg.chars().take(500).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sig(element: Value) -> String {
        let event = json!({ "mode": "replace", "pageUrl": "/a", "element": element });
        target_signature(event.as_object().unwrap())
    }

    #[test]
    fn bare_element_builds_wrap_and_insert_preflight() {
        for insert in [false, true] {
            let target = json!({ "tagName": "h1", "textContent": "Harbor Coffee", "id": "", "classes": [] });
            let mut event = json!({ "type": "generate", "id": "ab12cd34", "element": target });
            if insert {
                event["mode"] = json!("insert");
                event["insert"] = json!({ "anchor": event["element"].clone(), "position": "after" });
            }
            let command = build_generation_preflight(event.as_object().unwrap(), None).unwrap();
            assert_eq!(command.verb, if insert { "live-insert" } else { "live-wrap" });
            // impeccable#45: a flag and its value are one argument.
            for arg in ["--tag=h1", "--text=Harbor Coffee"] {
                assert!(command.args.iter().any(|a| a == arg), "{:?}", command.args);
            }
            assert!(!command.args.iter().any(|a| a.starts_with("--element-id") || a.starts_with("--classes")));
        }
        let empty = json!({ "type": "generate", "id": "ab12cd34", "element": {} });
        assert!(build_generation_preflight(empty.as_object().unwrap(), None).is_none());
    }

    #[test]
    fn signature_separates_picks_that_differ_only_in_text() {
        let base = json!({ "tagName": "div", "classes": ["card-body"] });
        let mut one = base.clone();
        one["textContent"] = json!("Company billing contact");
        let mut two = base.clone();
        two["textContent"] = json!("Checklist item detail");
        assert_ne!(sig(one.clone()), sig(two));
        assert!(sig(one).contains("\"text\":\"Company billing contact\""));
        assert!(sig(base).contains("\"text\":null"));
    }
}
