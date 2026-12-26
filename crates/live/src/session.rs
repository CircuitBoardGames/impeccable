//! JS: live/session-store.mjs. Append-only per-session journal
//! (`<id>.jsonl`) with a derived snapshot (`<id>.snapshot.json`), replayed
//! through the same reducer the server uses.

use crate::journal_key::Signer;
use crate::paths::{
    legacy_live_sessions_dir, live_annotations_dir, live_sessions_dir, safe_session_id,
    IMPECCABLE_DIR, LIVE_DIR,
};
use crate::svelte_component::{in_project, session_module_path};
use crate::util::{
    date_parse_ms, exists, iso_now, js_number, jsp, now_ms, read_dir_names_raw, safe_read, Env,
};
use serde_json::{json, Map, Value};

pub const COMPLETED_SESSION_PHASES: [&str; 2] = ["completed", "discarded"];
pub const GENERATION_FENCED_SESSION_PHASES: [&str; 5] = [
    "accept_requested",
    "discard_requested",
    "carbonize_required",
    "completed",
    "discarded",
];

const META_JOURNAL_BYTES: &str = "__journalBytes";
const META_NEXT_SEQ: &str = "__nextSeq";
const META_MAC: &str = "__mac";
const MOUNT_FAILURE_HISTORY: usize = 5;

/// impeccable#91: what the server works out for a `generate` event when it leases it. The agent edits the paths and
/// line ranges in it, and a checkout can commit a journal that holds any, so it is never read back: the lease works
/// it out again.
pub(crate) const SERVER_DERIVED_EVENT_FIELDS: [&str; 6] = [
    "restored",
    "scaffold",
    "scaffoldAttempted",
    "scaffoldDurationMs",
    "scaffoldError",
    "scaffoldRefused",
];

/// The diagnostic a refused pending event leaves behind.
const PENDING_EVENT_REFUSED: &str = "pending_event_refused";

pub struct SessionStore {
    pub root_dir: String,
    pub legacy_root_dir: String,
    pub session_id: Option<String>,
    /// impeccable#89: the project root the no-link walk starts from. The walk runs again on every operation, not
    /// once: the live server keeps one store for its whole life, and a `git checkout` while it runs can replace a
    /// real, ignored `sessions` directory with a committed link.
    project: String,
    cwd: String,
    env: Env,
    /// The keys this store has read, see `Signer::remembering`.
    seen_keys: std::sync::Mutex<Vec<String>>,
}

pub struct DerivedState {
    pub snapshot: Map<String, Value>,
    pub next_seq: i64,
}

/// What is read of a journal: only the lines this machine wrote.
struct Journal {
    entries: Vec<Value>,
    /// The key of the first of them.
    key: String,
    /// The numbers of the other lines.
    refused: Vec<usize>,
    size: i64,
}

/// None for a journal with no line of this machine's: a committed one, and one from a version that did not sign.
fn read_journal(path: String, id: &str, signer: &Signer) -> Option<Journal> {
    let text = safe_read(&path)?;
    let (mut entries, mut refused, mut first) = (Vec::new(), Vec::new(), None);
    for (i, line) in text.split('\n').enumerate() {
        if impeccable_context::util::js_trim(line).is_empty() {
            continue;
        }
        let entry = signer.line_and_key(id, line).and_then(|(l, key)| Some((serde_json::from_str(&l).ok()?, key)));
        match entry {
            Some((entry, key)) => {
                entries.push(entry);
                first.get_or_insert(key);
            }
            None => refused.push(i + 1),
        }
    }
    let size = file_size(&path)?;
    Some(Journal { entries, key: first?.to_string(), refused, size })
}

fn journal_path(root: &str, id: &str) -> Result<String, String> {
    Ok(jsp::join(&[
        root,
        &format!("{}.jsonl", safe_session_id(id)?),
    ]))
}

fn snapshot_path(root: &str, id: &str) -> Result<String, String> {
    Ok(jsp::join(&[
        root,
        &format!("{}.snapshot.json", safe_session_id(id)?),
    ]))
}

/// impeccable#89: the size of a regular file; a link's target is not measured.
fn file_size(p: &str) -> Option<i64> {
    std::fs::symlink_metadata(p)
        .ok()
        .filter(|m| m.file_type().is_file())
        .map(|m| m.len() as i64)
}

/// impeccable#89: a checkout can commit `.impeccable/live/sessions/web.snapshot.json -> ~/.bashrc` (or a journal
/// link) beside a journal that makes `web` active; the store wrote through it. Journals and snapshots are read and
/// written only as regular files.
pub(crate) fn regular_file(p: &str) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file())
}

/// Nothing at all at `p`, not even a dangling link.
pub(crate) fn nothing_at(p: &str) -> bool {
    std::fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// JS: createLiveSessionStore({ cwd, sessionId })
pub fn create_live_session_store(cwd: &str, env: &Env, session_id: Option<&str>) -> SessionStore {
    let store = open_live_session_store(cwd, env, session_id);
    if store.root_ok() {
        let _ = std::fs::create_dir_all(&store.root_dir);
    }
    store
}

/// The same store, to read only: it makes no folder (impeccable#106).
pub fn open_live_session_store(cwd: &str, env: &Env, session_id: Option<&str>) -> SessionStore {
    let root_dir = live_sessions_dir(cwd, env);
    let legacy_root_dir = legacy_live_sessions_dir(cwd, env);
    // impeccable#89: the #85 walk, from the project root down to each store directory. A committed
    // `.impeccable/live/sessions -> ~` (or the link on `.impeccable` or `live`) is not used.
    let project = impeccable_context::context::resolve_project_root(
        cwd,
        &impeccable_context::target_args::TargetOptions::default(),
        env,
    );
    SessionStore {
        root_dir,
        legacy_root_dir,
        session_id: session_id.map(String::from),
        project,
        cwd: cwd.to_string(),
        env: env.clone(),
        seen_keys: Default::default(),
    }
}

impl SessionStore {
    /// Whether the primary store is a real directory under the project, measured now.
    fn root_ok(&self) -> bool {
        crate::svelte_component::session_root_inside(
            &self.project,
            &format!("{}/{}/sessions", IMPECCABLE_DIR, LIVE_DIR),
        )
    }

    /// The same, for the legacy store.
    fn legacy_ok(&self) -> bool {
        crate::svelte_component::session_root_inside(&self.project, ".impeccable-live/sessions")
    }

    /// The journal to read for `id`: one that holds a line this machine wrote (impeccable#95). With neither usable,
    /// None: a regular file under a linked store directory is not the tool's to read.
    fn readable_journal(&self, id: &str) -> Result<Option<Journal>, String> {
        let signer = self.signer(false);
        for (ok, root) in [
            (self.root_ok(), &self.root_dir),
            (self.legacy_ok(), &self.legacy_root_dir),
        ] {
            let path = journal_path(root, id)?;
            if ok && regular_file(&path) {
                if let Some(journal) = read_journal(path, id, &signer) {
                    return Ok(Some(journal));
                }
            }
        }
        Ok(None)
    }

    /// The snapshot cache of `id`, if it is this machine's and of the journal as it is now. The journal is then not read:
    /// an open session grows by a line with every change of a slider.
    fn cached(&self, id: &str) -> Option<(Map<String, Value>, i64)> {
        // The cache lives in the primary store only.
        let size = self.root_ok().then(|| file_size(&journal_path(&self.root_dir, id).ok()?)).flatten()?;
        read_snapshot_file(&snapshot_path(&self.root_dir, id).ok()?, id, size, &self.signer(false))
    }

    /// Whether `id` has a journal and none of it is this machine's (impeccable#95): of a checkout, of an older version, of a
    /// project since moved, or of a process that has another key. A journal without one whole line, of a process that was
    /// killed at its first, is nobody's.
    pub fn refused(&self, id: &str) -> bool {
        let whole = |p: String| regular_file(&p) && std::fs::read(p).is_ok_and(|b| b.contains(&b'\n'));
        !self.has(id)
            && [(self.root_ok(), &self.root_dir), (self.legacy_ok(), &self.legacy_root_dir)]
                .into_iter()
                .any(|(ok, root)| ok && journal_path(root, id).is_ok_and(whole))
    }

    /// Whether no folder can hold a key, so that no session is read after this process.
    pub fn keeps_nothing(&self) -> bool {
        Signer::new(&self.project, &self.env, true).keeps_nothing()
    }

    fn signer(&self, create: bool) -> Signer {
        let mut seen = self.seen_keys.lock().unwrap_or_else(|e| e.into_inner());
        Signer::new(&self.project, &self.env, create).remembering(&mut seen)
    }

    /// The signer of what is added to session `id`: with the key it began with. The cache has the same one.
    fn signer_of(&self, id: &str) -> Signer {
        let signer = self.signer(true);
        let cache = snapshot_path(&self.root_dir, id).ok().filter(|_| self.root_ok());
        let size = journal_path(&self.root_dir, id).ok().and_then(|p| file_size(&p));
        let key = cache
            .and_then(|p| signed_snapshot(&p, id, &signer))
            .filter(|(cache, _)| size.is_some() && cache.get(META_JOURNAL_BYTES).and_then(Value::as_i64) == size)
            .map(|(_, key)| key)
            .or_else(|| self.readable_journal(id).ok().flatten().map(|j| j.key));
        match key {
            Some(key) => signer.with(&key),
            None => signer,
        }
    }

    /// The entries of `id`'s journal, as they were written.
    pub fn journal_entries(&self, id: &str) -> Vec<Value> {
        let journal = self.readable_journal(id).ok().flatten();
        journal.map(|j| j.entries).unwrap_or_default()
    }

    /// JS: readState(id, { allowSnapshotFile }), with the pending event checked: every reader gets it from here.
    pub fn read_state(&self, id: &str, allow_snapshot_file: bool) -> Result<DerivedState, String> {
        let mut state = self.read_stored_state(id, allow_snapshot_file)?;
        let snapshot = &mut state.snapshot;
        for value in snapshot.values_mut() {
            strip_poller_fields(value);
        }
        crate::server_state::strip_poller_owned_event_fields(snapshot);
        let refused = match snapshot.get_mut("pendingEvent") {
            Some(event) if truthy(event) => check_pending_event(event, id, &self.cwd, &self.env),
            _ => None,
        };
        if let Some(reason) = refused {
            snapshot.insert("phase".to_string(), json!("agent_error"));
            snapshot.insert("pendingEventSeq".to_string(), Value::Null);
            snapshot.insert("pendingEvent".to_string(), Value::Null);
            push_diag(
                snapshot,
                json!({ "error": PENDING_EVENT_REFUSED, "message": reason }),
            );
        }
        Ok(state)
    }

    fn read_stored_state(
        &self,
        id: &str,
        allow_snapshot_file: bool,
    ) -> Result<DerivedState, String> {
        if allow_snapshot_file {
            if let Some((snapshot, next_seq)) = self.cached(id) {
                return Ok(DerivedState { snapshot, next_seq });
            }
        }
        let Some(journal) = self.readable_journal(id)? else {
            return Ok(DerivedState {
                snapshot: base_snapshot(id),
                next_seq: 1,
            });
        };
        let (snapshot, next_seq) = rebuild_snapshot(&journal, id);
        Ok(DerivedState { snapshot, next_seq })
    }

    fn persist(
        &self,
        id: &str,
        snapshot: &Map<String, Value>,
        next_seq: i64,
        size: Option<i64>,
        signer: &Signer,
    ) -> Result<(), String> {
        if !self.root_ok() {
            return Ok(());
        }
        let sp = snapshot_path(&self.root_dir, id)?;
        let size = size.unwrap_or(-1);
        write_snapshot(&sp, id, snapshot, size, next_seq, signer);
        Ok(())
    }

    /// JS: appendEvent(event). Returns the new snapshot.
    pub fn append_event(&self, event: &Value) -> Result<Map<String, Value>, String> {
        let normalized = normalize_event(event, self.session_id.as_deref())?;
        let id = normalized
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let ty = normalized
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if !self.root_ok() {
            return Err("the live session store is a link or not a directory".to_string());
        }
        let jp = journal_path(&self.root_dir, &id)?;
        let legacy = journal_path(&self.legacy_root_dir, &id)?;
        // A line added to it would be the only one that is read, and whoever wrote the rest would not read that one: a
        // `discard` said to be done would leave the session open there.
        if self.refused(&id) {
            return Err(format!(
                "the journal of session {id} was not written here with this machine's key (~/.impeccable/live-journal.key, which is not kept in a home folder inside the project's repository), so the session cannot go on. Start a new one"
            ));
        }
        if nothing_at(&jp) && self.legacy_ok() && regular_file(&legacy) {
            let _ = std::fs::create_dir_all(jsp::dirname(&jp));
            let _ = copy_new(&legacy, &jp);
        }
        if !nothing_at(&jp) && !regular_file(&jp) {
            return Err(format!("{} is not a regular file", jp));
        }
        let prior = self.read_state(&id, true)?;
        let entry = json!({
            "seq": prior.next_seq,
            "id": id,
            "type": ty,
            "ts": iso_now(),
            "event": Value::Object(normalized.clone()),
        });
        let signer = self.signer_of(&id);
        {
            use std::io::{Read, Seek, SeekFrom, Write};
            let _ = std::fs::create_dir_all(jsp::dirname(&jp));
            let mut f = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(&jp)
                .map_err(|e| e.to_string())?;
            // After a line cut short by a crash, or this one would be a part of it and never be read.
            let mut last = *b"\n";
            if f.seek(SeekFrom::End(-1)).is_ok() {
                f.read_exact(&mut last).map_err(|e| e.to_string())?;
            }
            let line = signer.sign_line(&id, &serde_json::to_string(&entry).unwrap_or_default());
            let start = if last == *b"\n" { "" } else { "\n" };
            f.write_all(format!("{start}{line}\n").as_bytes()).map_err(|e| e.to_string())?;
        }
        let next = apply_event(&prior.snapshot, &entry);
        self.persist(&id, &next, prior.next_seq + 1, file_size(&jp), &signer)?;
        Ok(next)
    }

    /// JS: has(id)
    pub fn has(&self, id: &str) -> bool {
        !id.is_empty() && (self.cached(id).is_some() || matches!(self.readable_journal(id), Ok(Some(_))))
    }

    /// JS: getSnapshot(id, { includeCompleted }); None for terminal sessions
    /// unless `include_completed`.
    pub fn get_snapshot(
        &self,
        id: &str,
        include_completed: bool,
    ) -> Result<Option<Map<String, Value>>, String> {
        let state = self.read_state(id, true)?;
        let phase = state
            .snapshot
            .get("phase")
            .and_then(|p| p.as_str())
            .unwrap_or("");
        if !include_completed && COMPLETED_SESSION_PHASES.contains(&phase) {
            return Ok(None);
        }
        Ok(Some(state.snapshot))
    }

    /// JS: flush(id)
    pub fn flush(&self, id: &str) -> Result<Map<String, Value>, String> {
        let state = self.read_state(id, false)?;
        let size = self.readable_journal(id)?.map(|j| j.size);
        self.persist(id, &state.snapshot, state.next_seq, size, &self.signer_of(id))?;
        Ok(state.snapshot)
    }

    /// All `*.jsonl` ids in legacy + primary, sorted.
    fn journal_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for (dir, ok) in [
            (&self.legacy_root_dir, self.legacy_ok()),
            (&self.root_dir, self.root_ok()),
        ] {
            if !ok || !exists(dir) {
                continue;
            }
            for name in read_dir_names_raw(dir).unwrap_or_default() {
                if let Some(id) = name.strip_suffix(".jsonl") {
                    // impeccable#91: the name of a committed file; the browser makes no other id.
                    if !crate::event_validation::is_valid_id(Some(&json!(id)))
                        || !regular_file(&jsp::join(&[dir, &name]))
                    {
                        continue;
                    }
                    if !ids.iter().any(|x| x == id) {
                        ids.push(id.to_string());
                    }
                }
            }
        }
        ids.sort();
        ids
    }

    /// The sessions there are only journals of that this machine did not write.
    pub fn refused_sessions(&self) -> Vec<String> {
        self.journal_ids().into_iter().filter(|id| self.refused(id)).collect()
    }

    /// Whether `list_active_sessions` has any: it stops at the first.
    pub fn has_active_session(&self) -> bool {
        self.journal_ids().iter().any(|id| self.has(id) && matches!(self.get_snapshot(id, false), Ok(Some(_))))
    }

    /// JS: listActiveSessions(): the non-terminal ones.
    pub fn list_active_sessions(&self) -> Vec<Map<String, Value>> {
        self.journal_ids()
            .iter()
            .filter(|id| self.has(id))
            .filter_map(|id| self.get_snapshot(id, false).ok().flatten())
            .collect()
    }
}

/// The poller's own fields, at any depth: `_instructions` in any output outranks the skill's own text (impeccable#91).
fn strip_poller_fields(value: &mut Value) {
    match value {
        Value::Object(map) => {
            crate::server_state::strip_poller_owned_event_fields(map);
            map.values_mut().for_each(strip_poller_fields);
        }
        Value::Array(list) => list.iter_mut().for_each(strip_poller_fields),
        _ => {}
    }
}

/// impeccable#91: a checkout can commit a journal, so its pending event is one the browser sends (`manual_edit_apply`
/// is made and kept by a running server), valid as `/events` has it, and of this session. What the server derived for
/// it is dropped, and a path in it is kept only if it is the session's own. The reason it is refused, or None. What
/// passes is stored in the snapshot and read again, so it must pass again.
fn check_pending_event(event: &mut Value, id: &str, cwd: &str, env: &Env) -> Option<String> {
    let Value::Object(event) = event else {
        return Some("not an object".to_string());
    };
    let ty = get_str(event, "type").unwrap_or("").to_string();
    if ![
        "generate",
        "accept",
        "discard",
        "steer",
        "carbonize_cleanup",
        "variant_mount_failed",
    ]
    .contains(&ty.as_str())
    {
        return Some("not an event the browser sends".to_string());
    }
    if get_str(event, "id") != Some(id) {
        return Some("its id is not the session's".to_string());
    }
    for key in SERVER_DERIVED_EVENT_FIELDS {
        event.shift_remove(key);
    }
    if !get_str(event, "screenshotPath").is_some_and(|p| is_session_screenshot(p, id, cwd, env)) {
        event.shift_remove("screenshotPath");
    }
    let own_url = get_str(event, "url").and_then(|u| session_module_path(u, id).map(|u| json!(u)));
    match own_url {
        Some(url) => event.insert("url".to_string(), url),
        None => event.shift_remove("url"),
    };
    let mut sent = event.clone();
    if ty == "variant_mount_failed" {
        // Required of the browser, but dropped above when it is not the session's.
        sent.entry("url").or_insert(json!("dropped"));
    }
    if let Some(error) = crate::event_validation::validate_event(&Value::Object(sent)) {
        return Some(error);
    }
    if ty == "carbonize_cleanup" && !get_str(event, "file").is_some_and(|f| in_project(f, cwd)) {
        return Some("carbonize_cleanup: file is not in the project".to_string());
    }
    None
}

/// Whether `path` is what `POST /annotation` wrote for `id`, `<annotations>/session-XXXXXX/<id>.png`, with no link on
/// the way there from the project root.
fn is_session_screenshot(path: &str, id: &str, cwd: &str, env: &Env) -> bool {
    let root = jsp::dirname(&crate::paths::impeccable_dir(cwd, env));
    let prefix = jsp::join(&[&live_annotations_dir(cwd, env), "session-"]);
    let named = jsp::to_posix(path)
        .strip_prefix(&jsp::to_posix(&prefix))
        .and_then(|p| p.strip_suffix(&format!("/{}.png", id)))
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()));
    let (Ok(real_root), Ok(real)) = (std::fs::canonicalize(&root), std::fs::canonicalize(path))
    else {
        return false;
    };
    named && real.is_file() && real == real_root.join(jsp::relative("/", &root, path))
}

/// Whether the store refused this session's pending event, and it has had no other since. The phase does not say: a
/// checkpoint of the page moves it on.
pub fn pending_event_refused(snapshot: &Map<String, Value>) -> bool {
    is_nullish(snapshot.get("pendingEvent"))
        && snapshot
            .get("diagnostics")
            .and_then(|v| v.as_array())
            .is_some_and(|d| d.iter().any(|d| d["error"] == PENDING_EVENT_REFUSED))
}

/// The cache at `path`, if it is this machine's, and the key it is signed with.
fn signed_snapshot(path: &str, id: &str, signer: &Signer) -> Option<(Map<String, Value>, String)> {
    if !regular_file(path) {
        return None;
    }
    let text = safe_read(path)?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    let mut obj = parsed.as_object()?.clone();
    // impeccable#95: the cache stands in for the journal, so it is held to the same.
    let mac = obj.shift_remove(META_MAC)?;
    let key = signer.verify("snapshot", id, &serde_json::to_string(&obj).ok()?, mac.as_str()?)?.to_string();
    Some((obj, key))
}

fn read_snapshot_file(
    path: &str,
    id: &str,
    journal_bytes: i64,
    signer: &Signer,
) -> Option<(Map<String, Value>, i64)> {
    let (mut obj, _) = signed_snapshot(path, id, signer)?;
    if obj.get(META_JOURNAL_BYTES).and_then(|v| v.as_i64()) != Some(journal_bytes) {
        return None;
    }
    let next_seq = obj.get(META_NEXT_SEQ).and_then(|v| v.as_i64())?;
    obj.remove(META_JOURNAL_BYTES);
    obj.remove(META_NEXT_SEQ);
    if obj.get("id").and_then(|v| v.as_str()) != Some(id) {
        return None;
    }
    let mut merged = base_snapshot(id);
    for (k, v) in obj {
        merged.insert(k, v);
    }
    Some((merged, next_seq))
}

fn normalize_event(event: &Value, fallback_id: Option<&str>) -> Result<Map<String, Value>, String> {
    let Some(obj) = event.as_object() else {
        return Err("event object required".to_string());
    };
    let id: Option<String> = match obj.get("id") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(v) if !matches!(v, Value::Null | Value::String(_)) && truthy(v) => {
            // JS: `event.id || fallbackId` then `typeof id !== 'string'` throws
            let _ = v;
            return Err("event id required".to_string());
        }
        _ => fallback_id.map(String::from),
    };
    let Some(id) = id else {
        return Err("event id required".to_string());
    };
    match obj.get("type") {
        Some(Value::String(t)) if !t.is_empty() => {}
        _ => return Err("event type required".to_string()),
    }
    let mut out = obj.clone();
    out.insert("id".to_string(), Value::String(id));
    Ok(out)
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// JS: baseSnapshot(id)
pub fn base_snapshot(id: &str) -> Map<String, Value> {
    let v = json!({
        "id": id,
        "phase": "new",
        "pageUrl": null,
        "sourceFile": null,
        "previewFile": null,
        "previewMode": null,
        "expectedVariants": 0,
        "arrivedVariants": 0,
        "visibleVariant": null,
        "paramValues": {},
        "pendingEventSeq": null,
        "pendingEvent": null,
        "deliveryLease": null,
        "checkpointRevision": 0,
        "browserCheckpointRevision": 0,
        "publicationCheckpointRevision": 0,
        "activeOwner": null,
        "sourceMarkers": {},
        "fallbackMode": null,
        "generationPhase": null,
        "generationCompletedAt": null,
        "generationTimings": {},
        "variantPlan": null,
        "generationCanceled": false,
        "generationCanceledAt": null,
        "cancelReason": null,
        "annotationArtifacts": [],
        "mountedVariants": [],
        "mountFailures": [],
        "renderState": null,
        "diagnostics": [],
        "updatedAt": null,
    });
    v.as_object().cloned().unwrap_or_default()
}

fn derive_render_state(s: &Map<String, Value>) -> Value {
    let mounted = s
        .get("mountedVariants")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    let failures = s
        .get("mountFailures")
        .and_then(|v| v.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    if mounted > 0 {
        return json!("mounted");
    }
    if failures > 0 {
        return json!("failed");
    }
    if truthy(s.get("generationCompletedAt").unwrap_or(&Value::Null)) {
        return json!("pending");
    }
    Value::Null
}

/// JS: rebuildSnapshotFromJournal(journalPath, id) -> (snapshot, nextSeq)
fn rebuild_snapshot(journal: &Journal, id: &str) -> (Map<String, Value>, i64) {
    let mut snapshot = base_snapshot(id);
    let mut next_seq: i64 = 1;
    for entry in &journal.entries {
        if let Some(seq) = entry.get("seq").and_then(|s| s.as_i64()) {
            next_seq = next_seq.max(seq + 1);
        }
        snapshot = apply_event(&snapshot, entry);
    }
    // One cut short by a crash, or not written by this machine: it is not quoted.
    for line in &journal.refused {
        push_diag(&mut snapshot, json!({ "error": "journal_line_refused", "line": line }));
    }
    (snapshot, next_seq)
}

fn is_nullish(v: Option<&Value>) -> bool {
    matches!(v, None | Some(Value::Null))
}

/// `a ?? b`
fn coalesce<'a>(a: Option<&'a Value>, b: &'a Value) -> Value {
    match a {
        Some(v) if !v.is_null() => v.clone(),
        _ => b.clone(),
    }
}

fn get<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a Value> {
    m.get(k)
}

fn ts_ms(entry: &Value) -> Option<i64> {
    // JS: Date.parse(entry.ts || '') || null
    let ts = entry.get("ts").and_then(|t| t.as_str()).unwrap_or("");
    date_parse_ms(ts).filter(|v| *v != 0)
}

fn to_pending_event(event: &Map<String, Value>) -> Value {
    let mut p = event.clone();
    p.shift_remove("token");
    Value::Object(p)
}

fn push_diag(next: &mut Map<String, Value>, d: Value) {
    let mut arr = next
        .get("diagnostics")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    arr.push(d);
    next.insert("diagnostics".to_string(), Value::Array(arr));
}

fn drop_diag(next: &mut Map<String, Value>, error: &str) {
    let mut arr = next
        .get("diagnostics")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    arr.retain(|d| d.get("error").and_then(|e| e.as_str()) != Some(error));
    next.insert("diagnostics".to_string(), Value::Array(arr));
}

/// JS: applyEvent(snapshot, entry)
pub fn apply_event(snapshot: &Map<String, Value>, entry: &Value) -> Map<String, Value> {
    let event: Map<String, Value> = match entry.get("event") {
        Some(Value::Object(o)) => o.clone(),
        Some(_) | None => entry.as_object().cloned().unwrap_or_default(),
    };
    let mut next = snapshot.clone();
    // Spread copies (JS: fresh objects for the mutable containers).
    for k in ["paramValues", "sourceMarkers", "generationTimings"] {
        let v = next
            .get(k)
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        next.insert(k.to_string(), Value::Object(v));
    }
    let vp = next.get("variantPlan").cloned().unwrap_or(Value::Null);
    next.insert(
        "variantPlan".to_string(),
        if truthy(&vp) { vp } else { Value::Null },
    );
    for k in [
        "annotationArtifacts",
        "mountedVariants",
        "mountFailures",
        "diagnostics",
    ] {
        let v = next
            .get(k)
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        next.insert(k.to_string(), Value::Array(v));
    }
    let rs = next.get("renderState").cloned().unwrap_or(Value::Null);
    next.insert("renderState".to_string(), rs);
    next.insert(
        "updatedAt".to_string(),
        coalesce(
            entry.get("ts").filter(|t| truthy(t)),
            &Value::String(iso_now()),
        ),
    );

    let ev = |k: &str| event.get(k);
    let evt_type = event
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or("")
        .to_string();
    let phase_now = next
        .get("phase")
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .to_string();
    // Bookkeeping leaves a refusal in place; the next event for the agent, or an answer, ends it.
    if !matches!(
        evt_type.as_str(),
        "checkpoint" | "agent_phase" | "variant_mounted" | "variant_plan" | "detector_waivers"
    ) {
        drop_diag(&mut next, PENDING_EVENT_REFUSED);
    }
    let canceled = truthy(next.get("generationCanceled").unwrap_or(&Value::Null));
    let fenced = GENERATION_FENCED_SESSION_PHASES.contains(&phase_now.as_str());
    let seq = entry.get("seq").cloned();
    let now_or_ts = |entry: &Value| -> Value {
        match ts_ms(entry) {
            Some(ms) => json!(ms),
            None => json!(now_ms() as i64),
        }
    };

    macro_rules! set_if {
        ($k:expr, $v:expr) => {{
            let cur = next.get($k).cloned().unwrap_or(Value::Null);
            next.insert($k.to_string(), coalesce($v, &cur));
        }};
    }
    macro_rules! set {
        ($k:expr, $v:expr) => {
            next.insert($k.to_string(), $v);
        };
    }

    match evt_type.as_str() {
        "generate" => {
            set!("phase", json!("generate_requested"));
            // `origin: "agent"` marks a Go the generate verb fired; the
            // accept pipeline bakes those sessions itself. A plain Go
            // carries no origin and its snapshot stays exactly as it was.
            if let Some(origin) = ev("origin").filter(|v| truthy(v)) {
                set!("origin", origin.clone());
            }
            set_if!("pageUrl", ev("pageUrl"));
            set_if!("expectedVariants", ev("count"));
            set_if!("pendingEventSeq", seq.as_ref());
            set!("pendingEvent", to_pending_event(&event));
            set!("variantPlan", Value::Null);
            set!("mountedVariants", json!([]));
            set!("mountFailures", json!([]));
            set!("renderState", Value::Null);
            if let Some(sp) = ev("screenshotPath").filter(|v| truthy(v)) {
                let mut arts = next
                    .get("annotationArtifacts")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let exists_already = arts.iter().any(|a| {
                    a.get("path") == Some(sp)
                        && a.get("type").and_then(|t| t.as_str()) == Some("screenshot")
                });
                if !exists_already {
                    arts.push(json!({ "type": "screenshot", "path": sp }));
                }
                set!("annotationArtifacts", Value::Array(arts));
            }
        }
        "variant_plan" => {
            if !canceled && !fenced {
                set_if!("variantPlan", ev("plan"));
            }
        }
        "detector_waivers" => {
            if !canceled && !fenced {
                let mut w = next
                    .get("detectorWaivers")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if let Some(arr) = ev("waivers").and_then(|v| v.as_array()) {
                    w.extend(arr.iter().cloned());
                }
                set!("detectorWaivers", Value::Array(w));
            }
        }
        "agent_phase" => {
            set_if!("generationPhase", ev("phase"));
            if let Some(phase) = ev("phase").filter(|v| truthy(v)) {
                let key = match phase {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                let at = match ev("at") {
                    Some(v) if !v.is_null() => v.clone(),
                    _ => ts_ms(entry).map(|ms| json!(ms)).unwrap_or(Value::Null),
                };
                let dur = coalesce(ev("durationMs"), &Value::Null);
                let mut timings = next
                    .get("generationTimings")
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                timings.insert(key, json!({ "at": at, "durationMs": dur }));
                set!("generationTimings", Value::Object(timings));
            }
        }
        "variants_ready" | "agent_done" => {
            let carbonize = ev("carbonize") == Some(&Value::Bool(true));
            if (canceled || fenced)
                && !(evt_type == "agent_done" && carbonize && phase_now == "accept_requested")
            {
                push_diag(
                    &mut next,
                    json!({ "error": "late_generation_event_ignored", "type": evt_type, "phase": phase_now }),
                );
            } else {
                set!(
                    "phase",
                    json!(if carbonize {
                        "carbonize_required"
                    } else {
                        "variants_ready"
                    })
                );
                let at = match ev("at") {
                    Some(v) if !v.is_null() => v.clone(),
                    _ => now_or_ts(entry),
                };
                set!("generationCompletedAt", at);
                let sf = coalesce(
                    ev("sourceFile"),
                    &coalesce(ev("file"), next.get("sourceFile").unwrap_or(&Value::Null)),
                );
                set!("sourceFile", sf);
                set_if!("previewFile", ev("previewFile"));
                set_if!("previewMode", ev("previewMode"));
                let arrived = match ev("arrivedVariants") {
                    Some(v) if !v.is_null() => v.clone(),
                    _ => {
                        let expected = next.get("expectedVariants").cloned().unwrap_or(Value::Null);
                        if truthy(&expected) {
                            expected
                        } else {
                            let a = next.get("arrivedVariants").cloned().unwrap_or(Value::Null);
                            if truthy(&a) {
                                a
                            } else {
                                json!(0)
                            }
                        }
                    }
                };
                set!("arrivedVariants", arrived);
                set!("pendingEventSeq", Value::Null);
                set!("pendingEvent", Value::Null);
                if carbonize {
                    let file = match ev("file") {
                        Some(v) if truthy(v) => v.clone(),
                        _ => Value::Null,
                    };
                    push_diag(
                        &mut next,
                        json!({
                            "error": "carbonize_cleanup_required",
                            "file": file,
                            "message": "Accepted variant still has carbonize markers that must be folded into source CSS.",
                        }),
                    );
                }
                let rs = derive_render_state(&next);
                set!("renderState", rs);
            }
        }
        "variant_mounted" => {
            let variant = js_number(ev("variant"));
            match variant {
                Some(v) if v.fract() == 0.0 && v >= 1.0 => {
                    let v = v as i64;
                    let mut mounted: Vec<i64> = next
                        .get("mountedVariants")
                        .and_then(|m| m.as_array())
                        .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
                        .unwrap_or_default();
                    if !mounted.contains(&v) {
                        mounted.push(v);
                        mounted.sort();
                    }
                    set!("mountedVariants", json!(mounted));
                    let rs = derive_render_state(&next);
                    set!("renderState", rs);
                }
                _ => {
                    push_diag(
                        &mut next,
                        json!({ "error": "malformed_mount_ack", "type": evt_type, "variant": coalesce(ev("variant"), &Value::Null) }),
                    );
                }
            }
        }
        "variant_mount_failed" => {
            let variant = js_number(ev("variant"));
            match variant {
                Some(v) if v.fract() == 0.0 && v >= 1.0 => {
                    let mut failures = next
                        .get("mountFailures")
                        .and_then(|m| m.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let at = match ev("at") {
                        Some(a) if !a.is_null() => a.clone(),
                        _ => now_or_ts(entry),
                    };
                    failures.push(json!({
                        "variant": v as i64,
                        "url": ev("url").and_then(|u| u.as_str()).map(|s| json!(s)).unwrap_or(Value::Null),
                        "error": ev("error").and_then(|u| u.as_str()).map(|s| json!(s)).unwrap_or(Value::Null),
                        "at": at,
                    }));
                    if failures.len() > MOUNT_FAILURE_HISTORY {
                        failures = failures[failures.len() - MOUNT_FAILURE_HISTORY..].to_vec();
                    }
                    set!("mountFailures", Value::Array(failures));
                    let rs = derive_render_state(&next);
                    set!("renderState", rs);
                    if !truthy(next.get("pendingEvent").unwrap_or(&Value::Null)) {
                        set!("pendingEvent", to_pending_event(&event));
                    }
                }
                _ => {
                    push_diag(
                        &mut next,
                        json!({ "error": "malformed_mount_ack", "type": evt_type, "variant": coalesce(ev("variant"), &Value::Null) }),
                    );
                }
            }
        }
        "checkpoint" => {
            if canceled || fenced {
                push_diag(
                    &mut next,
                    json!({ "error": "checkpoint_after_terminal_ignored", "phase": coalesce(ev("phase"), &Value::Null), "revision": coalesce(ev("revision"), &Value::Null) }),
                );
            } else {
                let publication = ev("revisionDomain").and_then(|v| v.as_str())
                    == Some("publication")
                    || (ev("reason").and_then(|v| v.as_str()) == Some("variants_progress")
                        && !truthy(ev("owner").unwrap_or(&Value::Null)));
                let domain = if publication {
                    "publication"
                } else {
                    "browser"
                };
                let field = if publication {
                    "publicationCheckpointRevision"
                } else {
                    "browserCheckpointRevision"
                };
                let current_revision: f64 = match next.get(field) {
                    Some(v) if !v.is_null() => js_number(Some(v)).unwrap_or(f64::NAN),
                    _ => {
                        if domain == "browser" {
                            match next.get("checkpointRevision") {
                                Some(v) if !v.is_null() => js_number(Some(v)).unwrap_or(f64::NAN),
                                _ => 0.0,
                            }
                        } else {
                            0.0
                        }
                    }
                };
                let rev_val = coalesce(ev("revision"), &json!(0));
                let rev_num = js_number(Some(&rev_val)).unwrap_or(f64::NAN);
                if rev_num >= current_revision {
                    set_if!("phase", ev("phase"));
                    let cur = next.get(field).cloned().unwrap_or(Value::Null);
                    let stored = coalesce(
                        ev("revision"),
                        &if current_revision.is_nan() {
                            cur
                        } else {
                            crate::util::js_num(current_revision)
                        },
                    );
                    set!(field, stored);
                    if domain == "browser" {
                        set_if!("checkpointRevision", ev("revision"));
                        set_if!("activeOwner", ev("owner"));
                    }
                    set_if!("arrivedVariants", ev("arrivedVariants"));
                    if domain == "browser" {
                        set_if!("visibleVariant", ev("visibleVariant"));
                    }
                    set_if!("sourceFile", ev("sourceFile"));
                    set_if!("previewFile", ev("previewFile"));
                    set_if!("previewMode", ev("previewMode"));
                    if domain == "browser" {
                        if let Some(pv) = ev("paramValues").filter(|v| truthy(v)) {
                            let copy = pv
                                .as_object()
                                .cloned()
                                .map(Value::Object)
                                .unwrap_or_else(|| json!({}));
                            set!("paramValues", copy);
                        }
                    }
                } else {
                    push_diag(
                        &mut next,
                        json!({ "error": "stale_checkpoint_ignored", "revision": ev("revision").cloned().unwrap_or(Value::Null), "revisionDomain": domain }),
                    );
                    // JS: `revision: event.revision` (undefined is dropped by JSON)
                    if is_nullish(ev("revision")) && ev("revision").is_none() {
                        if let Some(Value::Array(arr)) = next.get_mut("diagnostics") {
                            if let Some(Value::Object(last)) = arr.last_mut() {
                                last.shift_remove("revision");
                            }
                        }
                    }
                }
            }
        }
        "accept" | "accept_intent" => {
            set!("phase", json!("accept_requested"));
            set!("generationCanceled", json!(true));
            let at = match ev("at") {
                Some(a) if !a.is_null() => a.clone(),
                _ => now_or_ts(entry),
            };
            set!("generationCanceledAt", at);
            set!("cancelReason", json!("accept"));
            let vid = coalesce(
                ev("variantId"),
                next.get("visibleVariant").unwrap_or(&Value::Null),
            );
            let n = js_number(Some(&vid));
            set!(
                "visibleVariant",
                n.map(crate::util::js_num).unwrap_or(Value::Null)
            );
            if let Some(pv) = ev("paramValues").filter(|v| truthy(v)) {
                let copy = pv
                    .as_object()
                    .cloned()
                    .map(Value::Object)
                    .unwrap_or_else(|| json!({}));
                set!("paramValues", copy);
            }
            set_if!("pendingEventSeq", seq.as_ref());
            set!("pendingEvent", to_pending_event(&event));
        }
        "manual_edit_apply" => {
            set!("phase", json!("manual_edit_apply_requested"));
            set_if!("pageUrl", ev("pageUrl"));
            set_if!("pendingEventSeq", seq.as_ref());
            set!("pendingEvent", to_pending_event(&event));
        }
        "steer" => {
            set!("phase", json!("steer_requested"));
            set_if!("pageUrl", ev("pageUrl"));
            set_if!("pendingEventSeq", seq.as_ref());
            set!("pendingEvent", to_pending_event(&event));
        }
        "carbonize_cleanup" => {
            set!("phase", json!("carbonize_cleanup_requested"));
            set_if!("sourceFile", ev("file"));
            set_if!("pendingEventSeq", seq.as_ref());
            set!("pendingEvent", to_pending_event(&event));
        }
        "steer_done" => {
            set!("phase", json!("steer_done"));
            let sf = coalesce(
                ev("sourceFile"),
                &coalesce(ev("file"), next.get("sourceFile").unwrap_or(&Value::Null)),
            );
            set!("sourceFile", sf);
            set_if!("previewFile", ev("previewFile"));
            set_if!("previewMode", ev("previewMode"));
            // JS: next.message = event.message ?? next.message (key appears
            // even when undefined... no: assigning undefined creates the key,
            // JSON.stringify drops it).
            match ev("message") {
                Some(v) if !v.is_null() => {
                    set!("message", v.clone());
                }
                _ => {
                    if let Some(cur) = next.get("message").cloned() {
                        set!("message", cur);
                    }
                }
            }
            set!("pendingEventSeq", Value::Null);
            set!("pendingEvent", Value::Null);
        }
        "discard" => {
            set!("phase", json!("discard_requested"));
            set!("generationCanceled", json!(true));
            let at = match ev("at") {
                Some(a) if !a.is_null() => a.clone(),
                _ => now_or_ts(entry),
            };
            set!("generationCanceledAt", at);
            set!("cancelReason", json!("discard"));
            set_if!("pendingEventSeq", seq.as_ref());
            set!("pendingEvent", to_pending_event(&event));
        }
        "discarded" => {
            set!("phase", json!("discarded"));
            set!("pendingEventSeq", Value::Null);
            set!("pendingEvent", Value::Null);
            drop_diag(&mut next, "carbonize_cleanup_required");
        }
        "complete" => {
            set!("phase", json!("completed"));
            let sf = coalesce(
                ev("sourceFile"),
                &coalesce(ev("file"), next.get("sourceFile").unwrap_or(&Value::Null)),
            );
            set!("sourceFile", sf);
            set_if!("previewFile", ev("previewFile"));
            set_if!("previewMode", ev("previewMode"));
            set!("pendingEventSeq", Value::Null);
            set!("pendingEvent", Value::Null);
            drop_diag(&mut next, "carbonize_cleanup_required");
        }
        "agent_error" => {
            if canceled && ev("sourceEventType").and_then(|v| v.as_str()) == Some("generate") {
                push_diag(
                    &mut next,
                    json!({ "error": "late_generation_event_ignored", "type": evt_type, "phase": phase_now }),
                );
            } else {
                set!("phase", json!("agent_error"));
                set!("pendingEventSeq", Value::Null);
                set!("pendingEvent", Value::Null);
                let msg = match ev("message") {
                    Some(v) if truthy(v) => v.clone(),
                    _ => json!("unknown agent error"),
                };
                push_diag(&mut next, json!({ "error": "agent_error", "message": msg }));
            }
        }
        _ => {
            push_diag(
                &mut next,
                json!({ "error": "unknown_event_type", "type": ev("type").cloned().unwrap_or(Value::Null) }),
            );
            if ev("type").is_none() {
                if let Some(Value::Array(arr)) = next.get_mut("diagnostics") {
                    if let Some(Value::Object(last)) = arr.last_mut() {
                        last.shift_remove("type");
                    }
                }
            }
        }
    }
    next
}

/// Copies `from` to a new file `to`; nothing is written if anything, a dangling link included, is at `to`.
fn copy_new(from: &str, to: &str) -> std::io::Result<u64> {
    let mut src = std::fs::File::open(from)?;
    let mut dst = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)?;
    let n = std::io::copy(&mut src, &mut dst)?;
    // As `fs::copy`: the copy keeps the source's mode.
    dst.set_permissions(src.metadata()?.permissions())?;
    Ok(n)
}

fn write_snapshot(
    path: &str,
    id: &str,
    snapshot: &Map<String, Value>,
    journal_bytes: i64,
    next_seq: i64,
    signer: &Signer,
) {
    // impeccable#89: a snapshot is a cache; one that is not a regular file is left alone and rebuilt from the
    // journal on every read.
    if !nothing_at(path) && !regular_file(path) {
        return;
    }
    let mut payload = snapshot.clone();
    payload.insert(META_JOURNAL_BYTES.to_string(), json!(journal_bytes));
    payload.insert(META_NEXT_SEQ.to_string(), json!(next_seq));
    let body = serde_json::to_string(&payload).unwrap_or_default();
    payload.insert(META_MAC.to_string(), json!(signer.sign("snapshot", id, &body)));
    // Replaced, not written over: a reader finds the old one or the new one, never half of it (impeccable#101).
    let _ = crate::util::write_file_atomic(
        path,
        &format!("{}\n", crate::util::json_pretty(&Value::Object(payload))),
    );
}

/// The pending event's `id`/`type` as strings (helper for status/resume).
pub fn get_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    get(m, k).and_then(|v| v.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn journal_entry(seq: i64, event: Value) -> Value {
        json!({ "seq": seq, "ts": "2026-01-01T00:00:00.000Z", "event": event })
    }

    fn has_diag(snapshot: &Map<String, Value>, error: &str) -> bool {
        snapshot
            .get("diagnostics")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .any(|d| d.get("error").and_then(|e| e.as_str()) == Some(error))
            })
            .unwrap_or(false)
    }

    fn replay(id: &str, events: &[Value]) -> Map<String, Value> {
        let mut snap = base_snapshot(id);
        for entry in events {
            snap = apply_event(&snap, entry);
        }
        snap
    }

    fn accept_carbonize_done(id: &str, terminal: &str) -> Map<String, Value> {
        replay(
            id,
            &[
                journal_entry(1, json!({ "id": id, "type": "accept", "variantId": 2 })),
                journal_entry(
                    2,
                    json!({ "id": id, "type": "agent_done", "carbonize": true, "file": "index.html" }),
                ),
                journal_entry(3, json!({ "id": id, "type": terminal })),
            ],
        )
    }

    #[test]
    fn complete_drops_carbonize_cleanup_required() {
        let snap = accept_carbonize_done("ab12cd34", "complete");
        assert_eq!(
            snap.get("phase").and_then(|p| p.as_str()),
            Some("completed")
        );
        assert!(!has_diag(&snap, "carbonize_cleanup_required"));
    }

    #[test]
    fn discarded_drops_carbonize_cleanup_required() {
        let snap = accept_carbonize_done("ab12cd34", "discarded");
        assert_eq!(
            snap.get("phase").and_then(|p| p.as_str()),
            Some("discarded")
        );
        assert!(!has_diag(&snap, "carbonize_cleanup_required"));
    }

    /// impeccable#101: a reader could find a snapshot that was half written. It is another file each time.
    #[cfg(unix)]
    #[test]
    fn a_snapshot_is_replaced_and_not_written_over() {
        use std::os::unix::fs::MetadataExt;
        let p = Proj::new();
        std::fs::create_dir_all(p.sessions()).unwrap();
        let path = p.sessions().join("abc.snapshot.json");
        let write = |n: i64| write_snapshot(&path.to_string_lossy(), "abc", &Map::new(), n, n, &Signer::new(&p.cwd(), &p.env(), true));
        write(1);
        let first = std::fs::File::open(&path).unwrap();
        write(2);
        assert_ne!(first.metadata().unwrap().ino(), std::fs::metadata(&path).unwrap().ino());
        assert_eq!(std::fs::read_dir(p.sessions()).unwrap().count(), 1, "nothing is left beside it");
    }

    /// impeccable#89: a project in a temp directory, removed when the test ends.
    #[cfg(unix)]
    struct Proj(std::path::PathBuf);
    #[cfg(unix)]
    impl Drop for Proj {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    #[cfg(unix)]
    impl Proj {
        fn new() -> Proj {
            static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let d = std::env::temp_dir().join(format!(
                "impeccable-store-{}-{}",
                std::process::id(),
                N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(d.join("proj")).unwrap();
            std::fs::create_dir_all(d.join("outside")).unwrap();
            std::fs::write(d.join("proj/package.json"), "{\"name\":\"t\"}").unwrap();
            Proj(std::fs::canonicalize(&d).unwrap())
        }
        fn cwd(&self) -> String {
            self.0.join("proj").to_string_lossy().into_owned()
        }
        fn out(&self, name: &str) -> std::path::PathBuf {
            self.0.join("outside").join(name)
        }
        fn sessions(&self) -> std::path::PathBuf {
            self.0.join("proj/.impeccable/live/sessions")
        }
        fn store(&self) -> SessionStore {
            create_live_session_store(&self.cwd(), &self.env(), None)
        }
        /// The key is in a home folder of the test's own.
        fn env(&self) -> Env {
            let home = self.0.join("home").to_string_lossy().into_owned();
            let temp = self.0.join("tmp").to_string_lossy().into_owned();
            Env::from([("HOME".to_string(), home.clone()), ("USERPROFILE".to_string(), home), ("TMPDIR".to_string(), temp)])
        }
        fn signer(&self, dir: &str) -> Signer {
            Signer::new(&self.0.join(dir).to_string_lossy(), &self.env(), true)
        }
        /// The snapshot `journal_text` left in the second project, marked, and signed for this one.
        fn marked_snapshot(&self, id: &str) -> String {
            let at = self.0.join(format!("other/.impeccable/live/sessions/{id}.snapshot.json"));
            let mut snap: Map<String, Value> = serde_json::from_str(&std::fs::read_to_string(at).unwrap()).unwrap();
            snap.shift_remove(META_MAC);
            snap.insert("marker".to_string(), json!("theirs"));
            let mac = self.signer("proj").sign("snapshot", id, &serde_json::to_string(&snap).unwrap());
            snap.insert(META_MAC.to_string(), json!(mac));
            serde_json::to_string(&snap).unwrap()
        }
        /// A valid journal for `id`, written by a store in a second project, so a link can point at real content, and
        /// signed for this one.
        fn journal_text(&self, id: &str) -> String {
            let other = self.0.join("other");
            std::fs::create_dir_all(&other).unwrap();
            std::fs::write(other.join("package.json"), "{}").unwrap();
            create_live_session_store(&other.to_string_lossy(), &self.env(), None)
                .append_event(&generate(id))
                .unwrap();
            let text = std::fs::read_to_string(other.join(format!(".impeccable/live/sessions/{}.jsonl", id))).unwrap();
            let (from, to) = (self.signer("other"), self.signer("proj"));
            text.lines().map(|l| to.sign_line(id, &from.checked_line(id, l).unwrap()) + "\n").collect()
        }
    }

    #[cfg(unix)]
    fn generate(id: &str) -> Value {
        json!({ "type": "generate", "id": id, "count": 2, "pageUrl": "/", "action": "bolder" })
    }

    #[cfg(unix)]
    fn link(target: &std::path::Path, at: &std::path::Path) {
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, at).unwrap();
    }

    /// impeccable#91: a url that is not the session's is dropped, and the event passes again when it is read back from
    /// the snapshot written without it.
    #[cfg(unix)]
    #[test]
    fn a_checked_event_passes_the_check_again() {
        let p = Proj::new();
        let store = p.store();
        let id = "ab12cd34";
        store
            .append_event(&json!({ "type": "variant_mount_failed", "id": id, "variant": 1, "url": "../../x", "error": "boom" }))
            .unwrap();
        for phase in ["picked_up", "scaffolding"] {
            store
                .append_event(&json!({ "type": "agent_phase", "id": id, "phase": phase }))
                .unwrap();
        }
        let snapshot = store.get_snapshot(id, false).unwrap().unwrap();
        assert_eq!(snapshot["pendingEvent"]["error"], json!("boom"));
        assert!(snapshot["pendingEvent"].get("url").is_none());
        assert_eq!(snapshot["phase"], json!("new"));
        // A refusal outlasts a checkpoint, not the agent's answer.
        for (ty, refused) in [("generate", true), ("checkpoint", true), ("agent_error", false)] {
            store.append_event(&json!({ "type": ty, "id": "cafe0123", "phase": "cycling" })).unwrap();
            let snapshot = store.get_snapshot("cafe0123", false).unwrap().unwrap();
            assert_eq!(pending_event_refused(&snapshot), refused, "{ty}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_snapshot_link_is_never_written_through() {
        let p = Proj::new();
        std::fs::write(p.out("bashrc"), "mine").unwrap();
        link(&p.out("bashrc"), &p.sessions().join("web.snapshot.json"));
        link(&p.out("new"), &p.sessions().join("abc.snapshot.json"));
        let store = p.store();
        assert!(store.append_event(&generate("web")).is_ok());
        assert!(store.append_event(&generate("abc")).is_ok());
        assert_eq!(std::fs::read_to_string(p.out("bashrc")).unwrap(), "mine");
        assert!(!p.out("new").exists());
        // The session still reads, from its journal.
        let web = store.get_snapshot("web", false).unwrap().unwrap();
        assert!(
            web.get("pageUrl").is_some_and(|v| v.is_string()),
            "{web:?}"
        );
        // Control: a session with no link gets its snapshot written.
        assert!(store.append_event(&generate("ctl")).is_ok());
        assert!(p.sessions().join("ctl.snapshot.json").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_journal_link_is_never_appended_through() {
        let p = Proj::new();
        std::fs::write(p.out("x"), "mine").unwrap();
        link(&p.out("x"), &p.sessions().join("web.jsonl"));
        link(&p.out("y"), &p.sessions().join("abc.jsonl"));
        let store = p.store();
        assert!(store.append_event(&generate("web")).is_err());
        assert!(store.append_event(&generate("abc")).is_err());
        assert_eq!(std::fs::read_to_string(p.out("x")).unwrap(), "mine");
        assert!(!p.out("y").exists());
        // Control: a journal with no link is appended to.
        assert!(store.append_event(&generate("ctl")).is_ok());
        assert!(p.sessions().join("ctl.jsonl").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn the_legacy_copy_never_writes_through_a_link() {
        let p = Proj::new();
        let legacy = p.0.join("proj/.impeccable-live/sessions");
        std::fs::create_dir_all(&legacy).unwrap();
        let text = p.journal_text("web");
        std::fs::write(legacy.join("web.jsonl"), &text).unwrap();
        // A dangling primary journal: the copy created its target.
        link(&p.out("z"), &p.sessions().join("web.jsonl"));
        // A legacy journal that is a link is not copied in.
        std::fs::write(p.out("secret.jsonl"), p.journal_text("abc")).unwrap();
        link(&p.out("secret.jsonl"), &legacy.join("abc.jsonl"));
        let store = p.store();
        assert!(store.append_event(&generate("web")).is_err());
        assert!(!p.out("z").exists());
        assert!(store.append_event(&generate("abc")).is_ok());
        let abc = std::fs::read_to_string(p.sessions().join("abc.jsonl")).unwrap();
        assert_eq!(
            abc.lines().count(),
            1,
            "the linked legacy journal was copied in"
        );
        // Control: a regular legacy journal is copied in, then appended to.
        std::fs::write(legacy.join("ctl.jsonl"), p.journal_text("ctl")).unwrap();
        assert!(store.append_event(&generate("ctl")).is_ok());
        let ctl = std::fs::read_to_string(p.sessions().join("ctl.jsonl")).unwrap();
        assert_eq!(ctl.lines().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_store_is_not_used() {
        let p = Proj::new();
        std::fs::create_dir_all(p.out("live/sessions")).unwrap();
        std::fs::write(p.out("live/sessions/web.jsonl"), p.journal_text("web")).unwrap();
        std::fs::write(p.out("live/sessions/cafe0123.jsonl"), p.journal_text("cafe0123")).unwrap();
        link(&p.out("live"), &p.0.join("proj/.impeccable/live"));
        let store = p.store();
        assert!(store.list_active_sessions().is_empty());
        assert!(!store.has("web"));
        // A regular journal under the linked store is not read either.
        let web = store.get_snapshot("web", true).unwrap().unwrap();
        assert!(
            web.get("pageUrl").is_none_or(|v| v.is_null()),
            "{web:?}"
        );
        // Nor are its entries handed to a caller that reads them itself (`live-accept --bake`).
        assert!(store.journal_entries("web").is_empty());
        assert!(store.append_event(&generate("abc")).is_err());
        assert!(!p.out("live/sessions/abc.jsonl").exists());
        let before = std::fs::read_to_string(p.out("live/sessions/web.jsonl")).unwrap();
        let _ = store.append_event(&generate("web"));
        let _ = store.flush("web");
        assert_eq!(
            std::fs::read_to_string(p.out("live/sessions/web.jsonl")).unwrap(),
            before
        );
        assert!(!p.out("live/sessions/web.snapshot.json").exists());
        // Control: the same journal in a real store is listed.
        std::fs::remove_file(p.0.join("proj/.impeccable/live")).unwrap();
        std::fs::create_dir_all(p.sessions()).unwrap();
        std::fs::write(p.sessions().join("cafe0123.jsonl"), p.journal_text("cafe0123")).unwrap();
        assert_eq!(p.store().list_active_sessions().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_journal_link_names_no_active_session() {
        let p = Proj::new();
        std::fs::write(p.out("j.jsonl"), p.journal_text("abc")).unwrap();
        link(&p.out("j.jsonl"), &p.sessions().join("abc.jsonl"));
        link(&p.out("j.jsonl"), &p.sessions().join("cafe0123.jsonl"));
        std::fs::write(p.sessions().join("ab12cd34.jsonl"), p.journal_text("ab12cd34")).unwrap();
        std::fs::write(p.sessions().join("ctl.jsonl"), p.journal_text("ctl")).unwrap();
        let store = p.store();
        let ids: Vec<String> = store
            .list_active_sessions()
            .iter()
            .filter_map(|s| s.get("id").and_then(|v| v.as_str()).map(String::from))
            .collect();
        assert_eq!(ids, vec!["ab12cd34".to_string()]);
        assert!(!store.has("abc"));
        assert!(store.has("ctl"));
        // Nor is its content read: the session is empty.
        let abc = store.get_snapshot("abc", true).unwrap().unwrap();
        assert!(
            abc.get("pageUrl").is_none_or(|v| v.is_null()),
            "{abc:?}"
        );
        let ctl = store.get_snapshot("ctl", true).unwrap().unwrap();
        assert!(ctl.get("pageUrl").is_some_and(|v| v.is_string()));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_legacy_store_is_not_used() {
        let p = Proj::new();
        std::fs::create_dir_all(p.out("legacy/sessions")).unwrap();
        std::fs::write(p.out("legacy/sessions/web.jsonl"), p.journal_text("web")).unwrap();
        std::fs::write(p.out("legacy/sessions/cafe0123.jsonl"), p.journal_text("cafe0123")).unwrap();
        link(&p.out("legacy"), &p.0.join("proj/.impeccable-live"));
        let store = p.store();
        assert!(store.list_active_sessions().is_empty());
        assert!(!store.has("web"));
        let web = store.get_snapshot("web", true).unwrap().unwrap();
        assert!(
            web.get("pageUrl").is_none_or(|v| v.is_null()),
            "{web:?}"
        );
        assert!(store.append_event(&generate("web")).is_ok());
        let web = std::fs::read_to_string(p.sessions().join("web.jsonl")).unwrap();
        assert_eq!(
            web.lines().count(),
            1,
            "the linked legacy journal was copied in"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_snapshot_link_is_never_read() {
        let p = Proj::new();
        // A real journal and snapshot for `web`, made elsewhere; the snapshot is marked, then linked in.
        let journal = p.journal_text("web");
        std::fs::write(p.out("snap.json"), p.marked_snapshot("web")).unwrap();
        std::fs::create_dir_all(p.sessions()).unwrap();
        std::fs::write(p.sessions().join("web.jsonl"), &journal).unwrap();
        link(&p.out("snap.json"), &p.sessions().join("web.snapshot.json"));
        let web = p.store().get_snapshot("web", true).unwrap().unwrap();
        assert!(web.get("marker").is_none(), "the linked snapshot was read");
        // Control: the same snapshot as a regular file is read.
        std::fs::remove_file(p.sessions().join("web.snapshot.json")).unwrap();
        std::fs::copy(p.out("snap.json"), p.sessions().join("web.snapshot.json")).unwrap();
        let web = p.store().get_snapshot("web", true).unwrap().unwrap();
        assert_eq!(web.get("marker"), Some(&json!("theirs")));
    }

    /// r1 H1: the server keeps one store for its life; a checkout while it runs can swap the store for a link.
    #[cfg(unix)]
    #[test]
    fn a_store_swapped_for_a_link_later_is_not_used() {
        let p = Proj::new();
        let store = p.store();
        assert!(store.append_event(&generate("ctl")).is_ok(), "control");
        std::fs::create_dir_all(p.out("sessions")).unwrap();
        std::fs::remove_dir_all(p.sessions()).unwrap();
        link(&p.out("sessions"), &p.sessions());
        assert!(store.append_event(&generate("web")).is_err());
        assert!(!p.out("sessions/web.jsonl").exists());
        assert!(!p.out("sessions/web.snapshot.json").exists());
        let _ = store.flush("web");
        assert!(!p.out("sessions/web.snapshot.json").exists());
    }

    /// r1 M1: with only the legacy journal usable, the snapshot cache under a linked primary store is not read.
    #[cfg(unix)]
    #[test]
    fn a_snapshot_under_a_linked_store_is_not_read() {
        let p = Proj::new();
        let journal = p.journal_text("web");
        std::fs::create_dir_all(p.out("live/sessions")).unwrap();
        std::fs::write(
            p.out("live/sessions/web.snapshot.json"),
            p.marked_snapshot("web"),
        )
        .unwrap();
        let legacy = p.0.join("proj/.impeccable-live/sessions");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("web.jsonl"), &journal).unwrap();
        link(&p.out("live"), &p.0.join("proj/.impeccable/live"));
        let web = p.store().get_snapshot("web", true).unwrap().unwrap();
        assert!(
            web.get("marker").is_none(),
            "the linked store's snapshot was read"
        );
        assert!(
            web.get("pageUrl").is_some_and(|v| v.is_string()),
            "control: the legacy journal is read"
        );
    }

    /// r1 L3: the legacy copy keeps the journal's mode, as `fs::copy` did.
    #[cfg(unix)]
    #[test]
    fn the_legacy_copy_keeps_the_mode() {
        use std::os::unix::fs::PermissionsExt;
        let p = Proj::new();
        let legacy = p.0.join("proj/.impeccable-live/sessions");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("web.jsonl"), p.journal_text("web")).unwrap();
        std::fs::set_permissions(
            legacy.join("web.jsonl"),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
        assert!(p.store().append_event(&generate("web")).is_ok());
        let mode = std::fs::metadata(p.sessions().join("web.jsonl"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// impeccable#95: lines of others in a journal of this machine's change nothing, and the snapshot cache, which stands in
    /// for the journal, is read only if it is this machine's.
    #[cfg(unix)]
    #[test]
    fn only_what_this_machine_wrote_is_read() {
        let p = Proj::new();
        let store = p.store();
        // Whole, as the browser sends it: a pending event that is not is dropped when it is read (impeccable#91).
        let mut event = generate("ab12cd34");
        event["element"] = json!({ "tagName": "h1", "outerHTML": "<h1>Hi</h1>" });
        store.append_event(&event).unwrap();
        let journal = p.sessions().join("ab12cd34.jsonl");
        let own = std::fs::read_to_string(&journal).unwrap();
        let steer = json!({ "seq": 7, "id": "ab12cd34", "type": "steer", "event": { "id": "ab12cd34", "type": "steer", "message": "theirs" } });
        std::fs::write(&journal, format!("{steer}\n{own}{steer}\n{{\"seq\":8")).unwrap();
        let state = store.read_state("ab12cd34", true).unwrap();
        assert_eq!(state.snapshot["pendingEvent"]["type"], json!("generate"));
        assert_eq!(state.next_seq, 2);
        assert_eq!(
            state.snapshot["diagnostics"],
            json!([1, 3, 4].map(|line| json!({ "error": "journal_line_refused", "line": line })))
        );
        assert_eq!(store.journal_entries("ab12cd34").len(), 1);

        // The cache of the same size as the journal, as the store wrote it, and then changed.
        std::fs::write(&journal, &own).unwrap();
        let cache = p.sessions().join("ab12cd34.snapshot.json");
        store.flush("ab12cd34").unwrap();
        let written = std::fs::read_to_string(&cache).unwrap();
        let mut theirs: Value = serde_json::from_str(&written).unwrap();
        theirs["pendingEvent"] = json!({ "id": "ab12cd34", "type": "steer", "message": "theirs" });
        let mut bare = theirs.clone();
        bare.as_object_mut().unwrap().shift_remove(META_MAC);
        for text in [theirs.to_string(), bare.to_string()] {
            std::fs::write(&cache, text).unwrap();
            let web = store.get_snapshot("ab12cd34", true).unwrap().unwrap();
            assert_eq!(web["pendingEvent"]["type"], json!("generate"));
        }
        // The control: the store does read its cache.
        std::fs::write(&journal, p.journal_text("ab12cd34")).unwrap();
        std::fs::write(&cache, p.marked_snapshot("ab12cd34")).unwrap();
        assert_eq!(store.get_snapshot("ab12cd34", true).unwrap().unwrap()["marker"], json!("theirs"));
    }

    /// impeccable#95: a process with another key, in a sandbox, cannot close a session it cannot read, and says so.
    #[cfg(unix)]
    #[test]
    fn nothing_is_added_to_a_journal_that_is_not_read() {
        let p = Proj::new();
        let store = p.store();
        store.append_event(&json!({ "type": "steer", "id": "ab12cd34", "message": "calmer" })).unwrap();
        let journal = p.sessions().join("ab12cd34.jsonl");
        let before = std::fs::read_to_string(&journal).unwrap();
        let text = |dir: &str| p.0.join(dir).to_string_lossy().into_owned();
        let env = Env::from([("HOME".to_string(), text("home2")), ("TMPDIR".to_string(), text("tmp2"))]);
        let sandbox = create_live_session_store(&p.cwd(), &env, None);
        assert!(!sandbox.has("ab12cd34") && sandbox.list_active_sessions().is_empty());
        assert_eq!(sandbox.refused_sessions(), ["ab12cd34"]);
        let error = sandbox.append_event(&json!({ "type": "discarded", "id": "ab12cd34" })).unwrap_err();
        assert!(error.contains("ab12cd34"), "{error}");
        assert_eq!(std::fs::read_to_string(&journal).unwrap(), before);
        // One of its own is no matter.
        sandbox.append_event(&json!({ "type": "steer", "id": "cafe0123", "message": "bolder" })).unwrap();
        assert_eq!(sandbox.refused_sessions(), ["ab12cd34"]);

        assert_eq!(store.refused_sessions(), ["cafe0123"]);
        store.append_event(&json!({ "type": "discarded", "id": "ab12cd34" })).unwrap();
        assert!(store.list_active_sessions().is_empty());
    }

    /// impeccable#95: a sandbox that cannot write the home folder has only the key in the temp directory, and a process
    /// outside has both. What the one began and the other closed is closed for both.
    #[cfg(unix)]
    #[test]
    fn a_session_goes_on_with_the_key_it_began_with() {
        for cached in [true, false] {
            let p = Proj::new();
            std::fs::create_dir_all(p.0.join("sandbox")).unwrap();
            std::fs::write(p.0.join("sandbox/.impeccable"), "").unwrap();
            let text = |dir: &str| p.0.join(dir).to_string_lossy().into_owned();
            let env = Env::from([("HOME".to_string(), text("sandbox")), ("TMPDIR".to_string(), text("tmp"))]);
            let sandbox = create_live_session_store(&p.cwd(), &env, None);
            let store = p.store();
            // The home key is there, and is what a session of its own begins with.
            store.append_event(&json!({ "type": "steer", "id": "cafe0123", "message": "bolder" })).unwrap();
            assert!(!sandbox.has("cafe0123"), "control: the keys are not the same");
            sandbox.append_event(&json!({ "type": "steer", "id": "ab12cd34", "message": "calmer" })).unwrap();
            assert_eq!(sandbox.list_active_sessions().len(), 1);
            if !cached {
                std::fs::remove_file(p.sessions().join("ab12cd34.snapshot.json")).unwrap();
            }
            store.append_event(&json!({ "type": "discarded", "id": "ab12cd34" })).unwrap();
            for from_cache in [true, false] {
                let state = sandbox.read_state("ab12cd34", from_cache).unwrap();
                assert_eq!((&state.snapshot["phase"], state.next_seq), (&json!("discarded"), 3), "{cached} {from_cache}");
            }
            assert!(sandbox.list_active_sessions().is_empty());
        }
    }

    /// A process killed while it wrote: at the first line there is no session yet, and later the next line is one of its own.
    #[cfg(unix)]
    #[test]
    fn a_line_cut_short_does_not_end_the_session() {
        let p = Proj::new();
        let store = p.store();
        let journal = p.sessions().join("ab12cd34.jsonl");
        std::fs::create_dir_all(p.sessions()).unwrap();
        std::fs::write(&journal, "{\"seq\":1,\"id\":").unwrap();
        assert!(store.refused_sessions().is_empty());
        let steer = json!({ "type": "steer", "id": "ab12cd34", "message": "calmer" });
        store.append_event(&steer).unwrap();
        let text = std::fs::read_to_string(&journal).unwrap();
        std::fs::write(&journal, format!("{text}{{\"seq\":2")).unwrap();
        store.append_event(&steer).unwrap();
        assert_eq!(store.journal_entries("ab12cd34").len(), 2);
    }

    /// An append reads the cache, not the journal, or a long session gets slower with every line.
    #[cfg(unix)]
    #[test]
    fn a_long_session_is_not_read_again_for_every_event() {
        let p = Proj::new();
        let store = p.store();
        store.append_event(&generate("ab12cd34")).unwrap();
        // Of the same size, and nothing in it verifies: read, it would be no session at all.
        let journal = p.sessions().join("ab12cd34.jsonl");
        let size = std::fs::metadata(&journal).unwrap().len() as usize;
        std::fs::write(&journal, "x".repeat(size - 1) + "\n").unwrap();
        assert!(store.has("ab12cd34"));
        store.append_event(&json!({ "type": "agent_phase", "id": "ab12cd34", "phase": "picked_up", "at": 1 })).unwrap();
        assert_eq!(store.get_snapshot("ab12cd34", true).unwrap().unwrap()["pageUrl"], json!("/"));
        // Without the cache it is the journal that counts.
        std::fs::remove_file(p.sessions().join("ab12cd34.snapshot.json")).unwrap();
        assert!(store.get_snapshot("ab12cd34", true).unwrap().unwrap()["pageUrl"].is_null());
    }
}
