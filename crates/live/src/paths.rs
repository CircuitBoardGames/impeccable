//! JS: lib/impeccable-paths.mjs (the live subset): `.impeccable/live` paths,
//! the live config path, server.json read/write, session ids.

use crate::journal_key::{is_the_file, number, Signer};
use crate::util::{exists, jsp, pid_reachable, read_json, Env};
use impeccable_context::context::resolve_project_root;
use impeccable_context::target_args::TargetOptions;
use serde_json::Value;

pub const IMPECCABLE_DIR: &str = ".impeccable";
pub const LIVE_DIR: &str = "live";

/// JS: getImpeccableDir(cwd)
pub fn impeccable_dir(cwd: &str, env: &Env) -> String {
    jsp::join(&[
        &resolve_project_root(cwd, &TargetOptions::default(), env),
        IMPECCABLE_DIR,
    ])
}

/// JS: getLiveDir(cwd)
pub fn live_dir(cwd: &str, env: &Env) -> String {
    jsp::join(&[&impeccable_dir(cwd, env), LIVE_DIR])
}

/// JS: getLiveConfigPath(cwd)
pub fn live_config_path(cwd: &str, env: &Env) -> String {
    jsp::join(&[&live_dir(cwd, env), "config.json"])
}

/// JS: resolveLiveConfigPath({ cwd, scriptsDir, env }). The legacy
/// `<scriptsDir>/config.json` fallback has no home in a single binary; the
/// primary path is returned when the env override is unset.
pub fn resolve_live_config_path(cwd: &str, env: &Env) -> String {
    if let Some(v) = env.get("IMPECCABLE_LIVE_CONFIG") {
        let t = impeccable_context::util::js_trim(v);
        if !t.is_empty() {
            return if jsp::is_absolute(t) {
                t.to_string()
            } else {
                jsp::resolve(cwd, &[t])
            };
        }
    }
    live_config_path(cwd, env)
}

/// JS: getLiveServerPath(cwd)
pub fn live_server_path(cwd: &str, env: &Env) -> String {
    jsp::join(&[&live_dir(cwd, env), "server.json"])
}

/// JS: getLegacyLiveServerPath(cwd)
pub fn legacy_live_server_path(cwd: &str, env: &Env) -> String {
    jsp::join(&[
        &resolve_project_root(cwd, &TargetOptions::default(), env),
        ".impeccable-live.json",
    ])
}

/// JS: getLiveSessionsDir(cwd)
pub fn live_sessions_dir(cwd: &str, env: &Env) -> String {
    jsp::join(&[&live_dir(cwd, env), "sessions"])
}

/// JS: getLegacyLiveSessionsDir(cwd)
pub fn legacy_live_sessions_dir(cwd: &str, env: &Env) -> String {
    jsp::join(&[
        &resolve_project_root(cwd, &TargetOptions::default(), env),
        ".impeccable-live",
        "sessions",
    ])
}

/// JS: getLiveAnnotationsDir(cwd)
pub fn live_annotations_dir(cwd: &str, env: &Env) -> String {
    jsp::join(&[&live_dir(cwd, env), "annotations"])
}

/// The record `live-server` writes on listen.
#[derive(Debug, Clone)]
pub struct ServerInfo {
    /// `pid` as recorded (any JSON value; only a number counts for liveness).
    pub pid: Option<i64>,
    pub port: Option<i64>,
    pub token: Option<String>,
    /// The parsed record verbatim.
    pub raw: Value,
}

impl ServerInfo {
    pub fn from_value(v: &Value) -> ServerInfo {
        ServerInfo {
            pid: v.get("pid").and_then(|p| p.as_i64()),
            // Only a TCP port: callers dial loopback with this, never with
            // `raw`, so `"port": "1@evil.example/x?"` stays off the wire (#1584).
            port: v.get("port").and_then(|p| p.as_i64()).or_else(|| {
                v.get("port")
                    .and_then(|p| p.as_str())
                    .and_then(|s| s.parse::<i64>().ok())
            }).filter(|p| (1..=65535).contains(p)),
            token: v.get("token").and_then(|t| t.as_str()).map(String::from),
            raw: v.clone(),
        }
    }
    /// `info.pid` was a JSON number.
    pub fn pid_is_number(&self) -> bool {
        matches!(self.raw.get("pid"), Some(Value::Number(_)))
    }
}

/// The id that the record is signed under: no session has a dot in its own.
const RECORD: &str = "server.json";

/// The folder whose `.impeccable` holds the state of `cwd`.
fn project(cwd: &str, env: &Env) -> String {
    jsp::dirname(&impeccable_dir(cwd, env))
}

/// The record at `file`, if a live server of this machine wrote it for `project`. A checkout can commit one with a port of its
/// choice, and whatever answers there can be the checkout's too: a dev server gives out the project's own files. So it is
/// signed with the key of the session journals (impeccable#113), or it is the very file that the server made: it says which
/// one, and no clone or unpacked archive can know that before. The second is for a command that has another home folder than
/// the server, and so another key (impeccable#126).
fn own_record(file: &str, project: &str, env: &Env) -> Option<Value> {
    let text = crate::util::safe_read(file)?;
    let mut record: Value = serde_json::from_str(&text).ok()?;
    let the_file = record["file"].as_str().is_some_and(|of| is_the_file(std::path::Path::new(file), of));
    // Windows has no such number. With no place for a key either (a home folder that is a repository), nothing tells one record
    // from another, and to refuse them all is to have no live mode there. Whether there is a place is known only by making the
    // key: before the first start there is none, and a record that is there then is not live mode's.
    let signer = Signer::new(project, env, cfg!(not(unix)));
    let cannot_tell = cfg!(not(unix)) && signer.keeps_nothing();
    if !the_file && !cannot_tell && signer.checked_line(RECORD, &text).is_none() {
        return None;
    }
    // Nobody else needs them, and `--background` prints the record.
    let members = record.as_object_mut()?;
    members.remove("mac");
    members.remove("file");
    Some(record)
}

/// The record in `app_root`, for the choice of an app.
pub fn own_server_info(app_root: &str, env: &Env) -> Option<Value> {
    own_record(&jsp::join(&[app_root, ".impeccable", "live", "server.json"]), app_root, env)
}

/// JS: readLiveServerInfo(cwd): `{ info, path }` or None. A record whose pid
/// is a number and no longer signalable is unlinked and skipped, and one that no live server of this machine wrote is skipped.
pub fn read_live_server_info(cwd: &str, env: &Env) -> Option<(ServerInfo, String)> {
    for file in [
        live_server_path(cwd, env),
        legacy_live_server_path(cwd, env),
    ] {
        let Some(v) = read_json(&file) else { continue };
        let info = ServerInfo::from_value(&v);
        if info.pid_is_number() && !info.pid.is_some_and(pid_reachable) {
            remove_own_record(&file, cwd, env);
            continue;
        }
        if let Some(record) = own_record(&file, &project(cwd, env), env) {
            return Some((ServerInfo::from_value(&record), file));
        }
    }
    None
}

/// A record that `read_live_server_info` skipped.
pub struct UnusedRecord {
    pub path: String,
    /// Whether the process it names runs. It can be a live server of an older version, and that one deletes `server.json`
    /// when it ends, whoever wrote it: a second server would be lost with it.
    pub running: bool,
    pub note: String,
}

/// The one in the place of `server.json`. The note names no process to end: a checkout can have written the file.
pub fn unused_record(cwd: &str, env: &Env) -> Option<UnusedRecord> {
    let path = live_server_path(cwd, env);
    if read_live_server_info(cwd, env).is_some() {
        return None;
    }
    let running = ServerInfo::from_value(&read_json(&path)?).pid.is_some_and(pid_reachable);
    let shown = crate::instructions::one_line(&path);
    let note = if running {
        format!("{shown} names a process that runs, but this version of live mode did not write it on this machine, so it was not used, and no other server can start. Ask the user. If they started a live server for this project with an older version and it still runs, they should end it where they started it, which removes the file. If they know of none, the file came with the project or was left behind: delete the file, and leave the process that it names alone, which can be any. Then start live mode again.")
    } else {
        format!("{shown} was not written by live mode on this machine, so it was not used. It came with the project or was left behind.")
    };
    Some(UnusedRecord { path, running, note })
}

/// JS: writeLiveServerInfo(cwd, info)
pub fn write_live_server_info(cwd: &str, env: &Env, info: &Value) -> String {
    let file = live_server_path(cwd, env);
    let signer = Signer::new(&project(cwd, env), env, true);
    // It holds the server's auth token: owner-only (deepsec impeccable#44).
    let _ = crate::util::write_secret_file_with(&file, |made| {
        let mut record = info.clone();
        record["file"] = Value::from(number(made).unwrap_or_default());
        signer.sign_line(RECORD, &serde_json::to_string(&record).unwrap_or_default())
    });
    file
}

/// JS: removeLiveServerInfo(cwd)
pub fn remove_live_server_info(cwd: &str, env: &Env) {
    for file in [
        live_server_path(cwd, env),
        legacy_live_server_path(cwd, env),
    ] {
        remove_own_record(&file, cwd, env);
    }
}

/// impeccable#116: a record behind a link is another project's. With any folder of the state linked, none is deleted.
fn remove_own_record(file: &str, cwd: &str, env: &Env) {
    if crate::roots::linked_state(cwd, env).is_none() {
        let _ = std::fs::remove_file(file);
    }
}

/// JS: safeSessionId(id): `/^[A-Za-z0-9_-]{1,128}$/` or an error message.
pub fn safe_session_id(id: &str) -> Result<&str, String> {
    let ok = !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if ok {
        Ok(id)
    } else {
        Err(format!("invalid session id: {}", id))
    }
}

pub fn file_exists(p: &str) -> bool {
    exists(p)
}
