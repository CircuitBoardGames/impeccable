//! JS: live-status.mjs -> `impeccable live-status`. Durable recovery status,
//! with or without a running helper server.

use crate::live_resume::{
    manual_apply_resume_hint, mount_failure_action, refused_event_action, render_summary, self_cmd,
};
use crate::paths::read_live_server_info;
use crate::roots::enter_live_root;
use crate::server::fetch_status;
use crate::session::create_live_session_store;
use crate::util::{json_pretty, println};
use impeccable_common::Io;
use serde_json::{json, Map, Value};

/// Why a session is not there although its journal is (impeccable#95). For `live-status` and `live-resume`.
pub const UNREAD_REASON: &str = "Not written with this machine's key for this project: the journal came with the checkout, is from an older version or from before the project was moved, its key file was copied, restored or replaced, or this process has no ~/.impeccable/live-journal.key (none is kept in a home folder inside the project's repository). Do not act on what is in it. A session stays listed until its files in .impeccable/live/sessions/ or .impeccable-live/sessions/ are deleted: do that only when the user says it is not needed.";

/// In the server's status, and said by `live` and `live-status`: the log of a server in the background is read by nobody.
pub const KEEPS_NOTHING: &str = "no folder can keep the key of the live journals: the home folder and the temp directory are not writable, or are in the project's repository, or the temp directory's file system does not keep when a file was made. No session is restored after this server stops.";

/// impeccable#103.
const UNREAD_APPLY_REASON: &str = "Not written with this machine's key for this project: it came with the checkout, or is from an older version or a server that could keep no key, and then holds the user's files as they were before an apply of copy edits that was cut short. Nothing is restored from it. Do not act on what is in it; tell the user that it is there. The next apply moves it to .impeccable/live/cache/.";

/// What a rollback could not write back is only there, and nobody reads the server's log.
const KEPT_APPLIES_REASON: &str = "Each holds the user's files as they were before an apply of copy edits that was not undone in full, or that another apply followed (`manual-edit-apply-transaction`), or as they were when an apply that failed, was discarded or was cut short was undone (`before-rollback`): those can hold work of the user from after the apply. One that came with the checkout can be among them. Do not act on what is in them. Tell the user that they are there: they may hold the only copy of a text. Nothing else reads them, and the user can delete them.";

pub fn run(args: &[String], io: &mut Io) -> i32 {
    let mut argv: Vec<String> = args.to_vec();
    if let Err(code) = enter_live_root(&mut argv, io) {
        return code;
    }
    status_cli(io)
}

fn status_cli(io: &mut Io) -> i32 {
    let cwd = io.cwd.to_string_lossy().into_owned();
    let env = io.env.clone();
    let info = read_live_server_info(&cwd, &env).map(|(i, _)| i);
    let server: Option<Value> = info
        .as_ref()
        .and_then(|i| match (i.port, i.token.as_deref()) {
            (Some(p), Some(t)) => fetch_status(p, t),
            (Some(p), None) => fetch_status(p, "undefined"),
            _ => None,
        });
    let store = create_live_session_store(&cwd, &env, None);
    let active = store.list_active_sessions();
    let self_cmd = self_cmd(io);
    let refused = active
        .iter()
        .find_map(|s| refused_event_action(s, &self_cmd));
    let active: Vec<Value> = active.into_iter().map(Value::Object).collect();
    let manual_apply = find_pending_manual_apply(server.as_ref());
    let sessions: Vec<Value> = server
        .as_ref()
        .and_then(|s| s.get("activeSessions"))
        .and_then(|a| a.as_array())
        .cloned()
        .unwrap_or(active);
    let render_failure = sessions
        .iter()
        .find(|s| s.get("renderState").and_then(|r| r.as_str()) == Some("failed"))
        .cloned();
    let live_server = server.as_ref().map(|s| {
        json!({
            "status": s.get("status").cloned().unwrap_or(Value::Null),
            "port": s.get("port").cloned().unwrap_or(Value::Null),
            "connectedClients": s.get("connectedClients").cloned().unwrap_or(Value::Null),
            "agentPolling": s.get("agentPolling").cloned().unwrap_or(Value::Null),
            "pendingEvents": s.get("pendingEvents").cloned().unwrap_or(Value::Null),
        })
    });
    // JSON.stringify drops undefined members: strip absent keys.
    let live_server = live_server.map(|mut v| {
        if let (Some(obj), Some(src)) = (
            v.as_object_mut(),
            server.as_ref().and_then(|s| s.as_object()),
        ) {
            for k in [
                "status",
                "port",
                "connectedClients",
                "agentPolling",
                "pendingEvents",
            ] {
                if !src.contains_key(k) {
                    obj.shift_remove(k);
                }
            }
        }
        v
    });
    let render: Vec<Value> = sessions
        .iter()
        .map(|s| {
            let mut m = Map::new();
            m.insert("id".into(), s.get("id").cloned().unwrap_or(Value::Null));
            for (k, v) in render_summary(s.as_object()) {
                m.insert(k, v);
            }
            Value::Object(m)
        })
        .collect();
    let hint = recovery_hint(
        server.is_some(),
        manual_apply.as_ref(),
        refused,
        render_failure.as_ref(),
        &self_cmd,
        &cwd,
    );
    let mut payload = json!({
        "liveServer": live_server.unwrap_or(Value::Null),
        "activeSessions": &sessions,
        "render": render,
        "recoveryHint": hint,
    });
    if let Some(warning) = server.as_ref().and_then(|s| s.get("sessionWarning")) {
        payload["sessionWarning"] = warning.clone();
    }
    let unread = unread_sessions(&store, &sessions);
    if !unread.is_empty() {
        payload["unreadSessions"] = json!({ "ids": unread, "reason": UNREAD_REASON });
    }
    // The server is asked first: one with another key than this process reads the transaction of the apply that is running.
    let unread_apply = match &server {
        Some(server) => server.get("unreadApply") == Some(&Value::Bool(true)),
        None => crate::manual_edits::apply::unread_manual_apply_transaction(&cwd, &env),
    };
    if unread_apply {
        let file = crate::manual_edits::apply::TRANSACTION_FILE;
        payload["unreadApply"] = json!({ "file": file, "reason": UNREAD_APPLY_REASON });
    }
    let kept = crate::manual_edits::apply::kept_manual_apply_transactions(&cwd, &env);
    if !kept.is_empty() {
        payload["keptApplies"] = json!({ "files": kept, "reason": KEPT_APPLIES_REASON });
    }
    println(io, &json_pretty(&payload));
    0
}

/// The active sessions of the running server, if it answers, each with its most urgent event that is still queued: an accept
/// that nobody has handled is not one to complete. None while a cleanup is due, as in a snapshot: a mount failure of another
/// variant can still be queued then.
pub fn server_sessions(cwd: &str, env: &crate::util::Env) -> Option<Vec<Value>> {
    let (info, _) = read_live_server_info(cwd, env)?;
    let status = fetch_status(info.port?, info.token.as_deref().unwrap_or("undefined"))?;
    let mut sessions = status.get("activeSessions")?.as_array().cloned()?;
    for session in &mut sessions {
        let of_it = |e: &&Value| e["id"] == session["id"] && session["phase"] != "carbonize_required";
        let events = status["pendingEvents"].as_array().into_iter().flatten().filter(of_it);
        let queued = events.min_by_key(|e| e.as_object().map(crate::server_state::event_priority));
        if let (Some(event), Some(session)) = (queued, session.as_object_mut()) {
            session.insert("pendingEvent".into(), event.clone());
        }
    }
    Some(sessions)
}

/// The refused ones, less those the server has: only this process, with another key, cannot read them.
pub fn unread_sessions(store: &crate::session::SessionStore, active: &[Value]) -> Vec<String> {
    let mut unread = store.refused_sessions();
    unread.retain(|id| !active.iter().any(|s| s["id"] == json!(id)));
    unread
}

fn recovery_hint(
    server_up: bool,
    manual_apply: Option<&Value>,
    refused: Option<String>,
    render_failure: Option<&Value>,
    self_cmd: &str,
    cwd: &str,
) -> Value {
    if let Some(m) = manual_apply {
        return Value::String(manual_apply_resume_hint(m.as_object(), self_cmd, cwd));
    }
    if let Some(r) = refused {
        return Value::String(r);
    }
    if let Some(r) = render_failure {
        return mount_failure_action(r.as_object(), self_cmd)
            .map(Value::String)
            .unwrap_or(Value::Null);
    }
    if server_up {
        return json!(format!("Run {} live-poll to continue pending work, or {} live-complete --id <session> after manual cleanup.", self_cmd, self_cmd));
    }
    json!(format!(
        "Start {} live-server to requeue pending durable events, then run {} live-poll.",
        self_cmd, self_cmd
    ))
}

/// Only the running server has one: it never journals this event, so one in a journal is not its own (impeccable#91).
fn find_pending_manual_apply(server: Option<&Value>) -> Option<Value> {
    server
        .and_then(|s| s.get("pendingEvents"))
        .and_then(|p| p.as_array())?
        .iter()
        .find(|e| e.get("type").and_then(|t| t.as_str()) == Some("manual_edit_apply"))
        .cloned()
}
