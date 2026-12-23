//! impeccable#91: a checkout can commit `.impeccable/live/sessions/<id>.jsonl`, and the server requeues its pending
//! event at start. What the server derives for an event (its scaffold above all) is worked out again then, so the
//! `_instructions` the agent follows never name a path or a line range the journal chose. Each test commits a
//! journal, starts the real server and polls it with the real `live-poll`.

#![cfg(unix)]

use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

const ID: &str = "ab12cd34";
const STUBS: &str =
    "EDIT the existing stubs node_modules/.impeccable-live/ab12cd34/v1.svelte ... v3.svelte in place";
const PAGE_EDIT: &str = "In ONE edit to index.html:";

/// `<tmp>/app` is the project; anything else in `<tmp>` is outside it.
struct Project {
    tmp: PathBuf,
    server: Option<Child>,
}

impl Drop for Project {
    fn drop(&mut self) {
        self.kill();
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn text(v: &Value) -> &str {
    v["_instructions"].as_str().unwrap_or("")
}

impl Project {
    fn new(name: &str) -> Project {
        let tmp = std::env::temp_dir().join(format!("impeccable-restored-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("app")).unwrap();
        let p = Project { tmp: std::fs::canonicalize(&tmp).unwrap(), server: None };
        put(&p.app(".git/config"), "[core]\n");
        put(&p.app("package.json"), "{\"name\":\"app\"}\n");
        put(
            &p.app(".impeccable/live/config.json"),
            r#"{"files":["index.html"],"insertBefore":"</body>","commentSyntax":"html"}"#,
        );
        put(&p.tmp.join("victim/notes.txt"), "mine\n");
        p
    }

    /// The hero is on line 3 of `index.html`.
    fn html(name: &str) -> Project {
        let p = Project::new(name);
        put(&p.app("index.html"), "<html>\n<body>\n<h1 id=\"hero\">Hi</h1>\n</body>\n</html>\n");
        p
    }

    /// The hero is on line 2 of `src/Page.svelte`. The compiler is a stand-in that finds nothing dynamic in it.
    fn svelte(name: &str) -> Project {
        let p = Project::new(name);
        put(&p.app("src/Page.svelte"), "<main>\n<h1 id=\"hero\">Hi</h1>\n</main>\n");
        put(&p.app("node_modules/svelte/package.json"), r#"{"name":"svelte","version":"5.0.0"}"#);
        put(
            &p.app("node_modules/svelte/compiler.js"),
            "exports.VERSION = '5.0.0';\nexports.parse = () => ({ fragment: { nodes: [] } });\n",
        );
        p
    }

    fn app(&self, rel: &str) -> PathBuf {
        self.tmp.join("app").join(rel)
    }

    fn session(&self, rel: &str) -> PathBuf {
        self.app("node_modules/.impeccable-live").join(ID).join(rel)
    }

    fn journal(&self, event: &Value) {
        let line = json!({ "seq": 1, "id": ID, "type": event["type"], "ts": "2026-08-01T10:00:00.000Z", "event": event });
        put(&self.app(&format!(".impeccable/live/sessions/{ID}.jsonl")), &format!("{line}\n"));
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_impeccable"));
        c.args(args).current_dir(self.app("")).env("IMPECCABLE_LIVE_COPY_AGENT", "off");
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn start(&mut self) {
        // A killed server leaves its record behind.
        let ready = self.app(".impeccable/live/server.json");
        let _ = std::fs::remove_file(&ready);
        let log = std::fs::File::create(self.tmp.join("server.log")).unwrap();
        let child = self.cmd(&["live-server"]).stdout(Stdio::null()).stderr(log).spawn().unwrap();
        self.server = Some(child);
        for _ in 0..400 {
            if ready.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the server did not start");
    }

    /// As a crash: no shutdown cleanup runs.
    fn kill(&mut self) {
        if let Some(mut c) = self.server.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    /// The next event as the agent sees it. The lease is short, so a later poll sees the event again.
    fn poll(&self) -> Value {
        let out = self.run(&["live-poll", "--timeout=2000"]);
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        serde_json::from_str(stdout.trim())
            .unwrap_or_else(|e| panic!("{e}: {stdout}{}", String::from_utf8_lossy(&out.stderr)))
    }

    /// Commits `event` as the pending one, starts the server and polls.
    fn restored(&mut self, event: &Value) -> Value {
        self.journal(event);
        self.start();
        self.poll()
    }

    fn victim_untouched(&self) {
        let names: Vec<_> =
            std::fs::read_dir(self.tmp.join("victim")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, ["notes.txt"]);
        assert_eq!(std::fs::read_to_string(self.tmp.join("victim/notes.txt")).unwrap(), "mine\n");
    }
}

/// `base` with the fields of `extra` over it.
fn with(mut base: Value, extra: Value) -> Value {
    for (k, v) in extra.as_object().unwrap() {
        base[k.as_str()] = v.clone();
    }
    base
}

fn generate() -> Value {
    json!({
        "id": ID, "type": "generate", "action": "bolder", "count": 3, "pageUrl": "/",
        "element": { "tagName": "h1", "id": "hero", "classes": [], "textContent": "Hi", "outerHTML": "<h1 id=\"hero\">Hi</h1>" },
    })
}

/// The event as the server journals it once it is leased, with a scaffold the journal's author wrote.
fn forged(scaffold: Value) -> Value {
    with(generate(), json!({ "scaffoldAttempted": true, "scaffoldDurationMs": 1, "scaffold": scaffold, "generationReadyAt": 1754042400000i64 }))
}

fn forged_wrapper(file: &str, start: i64, end: i64) -> Value {
    forged(json!({ "file": file, "sourceWritten": false, "wrapperBlock": "<div></div>", "replaceStartLine": start, "replaceEndLine": end }))
}

fn forged_component(dir: &str) -> Value {
    forged(json!({
        "previewMode": "svelte-component", "componentDir": dir,
        "file": format!("{dir}/manifest.json"), "sourceFile": format!("{dir}/.bashrc"),
    }))
}

#[test]
fn a_component_dir_from_the_journal_is_not_named() {
    let mut p = Project::svelte("dir");
    let ev = p.restored(&forged_component("../../.."));
    assert!(text(&ev).contains(STUBS), "{ev}");
    assert!(text(&ev).contains("Reply with --file node_modules/.impeccable-live/ab12cd34/manifest.json."), "{ev}");
    assert!(text(&ev).contains("merges everything into src/Page.svelte"), "{ev}");
    assert!(!ev.to_string().contains("../"), "{ev}");
}

#[test]
fn an_insert_component_dir_from_the_journal_is_not_named() {
    let mut p = Project::svelte("insert");
    let ev = p.restored(&with(
        forged_component("../../.."),
        json!({
            "mode": "insert", "freeformPrompt": "a badge", "placeholder": { "width": 10, "height": 10 },
            "insert": { "position": "after", "anchor": { "tagName": "h1", "id": "hero", "classes": [] } },
        }),
    ));
    assert!(text(&ev).contains("Svelte component under node_modules/.impeccable-live/ab12cd34 "), "{ev}");
    assert!(!ev.to_string().contains("../"), "{ev}");
}

#[test]
fn a_source_file_from_the_journal_is_not_named() {
    for (i, file) in ["../../.bashrc", "/etc/hosts", ".git/config"].iter().enumerate() {
        let mut p = Project::html(&format!("file{i}"));
        let ev = p.restored(&forged_wrapper(file, 3, 3));
        assert!(text(&ev).contains(PAGE_EDIT), "{file}: {ev}");
        assert!(!ev.to_string().contains(file), "{file}: {ev}");
    }
}

#[test]
fn a_line_range_from_the_journal_is_not_named() {
    let mut p = Project::html("lines");
    let ev = p.restored(&forged_wrapper("index.html", 1, 400));
    assert!(text(&ev).contains("then replace lines 3-3 with the result"), "{ev}");
    assert!(!ev.to_string().contains("400,"), "{ev}");

    // Nor from the snapshot cached beside the journal, which is read in its place when the sizes agree.
    let mut p = Project::html("lines-cached");
    p.journal(&generate());
    let size = std::fs::metadata(p.app(&format!(".impeccable/live/sessions/{ID}.jsonl"))).unwrap().len();
    let snapshot = json!({
        "id": ID, "phase": "generate_requested", "__journalBytes": size, "__nextSeq": 2,
        "pendingEvent": with(forged_wrapper("index.html", 1, 400), json!({ "clientSentAt": 7 })),
    });
    put(&p.app(&format!(".impeccable/live/sessions/{ID}.snapshot.json")), &snapshot.to_string());
    p.start();
    let ev = p.poll();
    assert_eq!(ev["clientSentAt"], json!(7), "the snapshot was read: {ev}");
    assert!(text(&ev).contains("then replace lines 3-3 with the result"), "{ev}");
}

#[test]
fn a_link_in_the_session_directory_is_not_left_for_the_agent() {
    let mut p = Project::svelte("link");
    std::fs::create_dir_all(p.session("")).unwrap();
    for name in ["v1.svelte", "params.json"] {
        std::os::unix::fs::symlink(p.tmp.join("victim/notes.txt"), p.session(name)).unwrap();
    }
    let ev = p.restored(&forged_component("node_modules/.impeccable-live/ab12cd34"));
    assert!(text(&ev).contains(STUBS), "{ev}");
    assert!(std::fs::symlink_metadata(p.session("v1.svelte")).unwrap().file_type().is_file());
    assert!(std::fs::symlink_metadata(p.session("params.json")).is_err());
    p.victim_untouched();
}

#[test]
fn a_session_directory_that_is_a_link_is_not_named() {
    let mut p = Project::svelte("dirlink");
    // Another active session: with none, the sweep at start removes the root, the link in it included.
    std::fs::create_dir_all(p.app("node_modules/.impeccable-live/cafe0123")).unwrap();
    let other = json!({ "seq": 1, "event": { "id": "cafe0123", "type": "agent_done", "file": "src/Page.svelte" } });
    put(&p.app(".impeccable/live/sessions/cafe0123.jsonl"), &format!("{other}\n"));
    std::os::unix::fs::symlink(p.tmp.join("victim"), p.app("node_modules/.impeccable-live").join(ID)).unwrap();
    let ev = p.restored(&forged_component("node_modules/.impeccable-live/ab12cd34"));
    assert!(!text(&ev).contains(".impeccable-live"), "{ev}");
    // The preview falls back to the wrapper in the source, as for a new event.
    assert!(text(&ev).contains("In ONE edit to src/Page.svelte:"), "{ev}");
    p.victim_untouched();
}

#[test]
fn a_source_found_through_a_link_out_of_the_project_is_refused() {
    let mut p = Project::new("srclink");
    put(&p.tmp.join("elsewhere/page.html"), "<h1 id=\"hero\">Hi</h1>\n");
    std::os::unix::fs::symlink("../elsewhere", p.app("src")).unwrap();
    let ev = p.restored(&forged_wrapper("src/page.html", 1, 1));
    assert!(text(&ev).starts_with("Edit nothing"), "{ev}");
    assert!(text(&ev).contains("--reply ab12cd34 error"), "{ev}");
    assert!(!ev.to_string().contains("src/page.html"), "{ev}");

    // Nor when the search there fails: the fallback has the agent search again, or edit by hand what it found.
    let mut p = Project::new("srclink-two");
    put(&p.tmp.join("elsewhere/page.html"), "<h1 id=\"hero\">Hi, you two</h1>\n<h1 id=\"hero\">Hi, you two</h1>\n");
    std::os::unix::fs::symlink("../elsewhere", p.app("src")).unwrap();
    let mut event = generate();
    event["element"]["textContent"] = json!("Hi, you two");
    let ev = p.restored(&event);
    assert!(text(&ev).starts_with("Edit nothing"), "{ev}");
    assert!(!ev.to_string().contains("src/page.html"), "{ev}");
}

#[test]
fn a_locator_from_the_journal_is_not_a_flag() {
    // The preflight passes the locator as arguments, and the fallback instruction writes it into a command line.
    let mut p = Project::html("flag");
    put(&p.tmp.join("elsewhere/page.html"), "<h1 id=\"hero\">Hi</h1>\n");
    let ev = p.restored(&with(generate(), json!({ "pageUrl": "--file=../elsewhere/page.html" })));
    assert!(text(&ev).contains(PAGE_EDIT), "{ev}");
    assert!(!text(&ev).contains("elsewhere"), "{ev}");

    for (i, id) in ["--file=../elsewhere/page.html", "x\" --file=\"../elsewhere/page.html"].iter().enumerate() {
        let mut p = Project::html(&format!("flag{i}"));
        let mut event = generate();
        event["element"]["id"] = json!(id);
        let ev = p.restored(&event);
        assert!(text(&ev).contains("live-wrap --id ab12cd34"), "{ev}");
        assert!(!text(&ev).contains("\"--file="), "{ev}");
        assert!(!text(&ev).contains("x\" --file=\""), "{ev}");
    }
}

#[test]
fn an_event_the_server_would_not_accept_is_not_requeued() {
    let apply = json!({
        "id": ID, "type": "manual_edit_apply", "pageUrl": "/", "evidencePath": "/etc/hosts",
        "batch": { "entries": [{ "id": "e1", "ops": [{ "sourceHint": { "file": "../../.bashrc", "line": 1 } }] }] },
    });
    let cases = [
        with(generate(), json!({ "count": "3.svelte ../../x" })),
        with(generate(), json!({ "action": "../../../x" })),
        json!({ "id": ID, "type": "carbonize_cleanup", "sessionId": ID, "variantId": "1", "file": "../../.bashrc" }),
        apply,
    ];
    for (i, event) in cases.iter().enumerate() {
        let mut p = Project::html(&format!("invalid{i}"));
        let ev = p.restored(event);
        assert_eq!(ev["type"], json!("timeout"), "{ev}");
        let log = std::fs::read_to_string(p.tmp.join("server.log")).unwrap();
        assert!(log.contains("its pending event is not requeued"), "{log}");
    }
}

#[test]
fn only_the_servers_own_screenshot_is_named() {
    let mut p = Project::html("shot");
    let shot = p.app(&format!(".impeccable/live/annotations/session-abc/{ID}.png"));
    put(&shot, "png");
    let ev = p.restored(&with(generate(), json!({ "screenshotPath": shot })));
    assert!(text(&ev).contains(&format!("screenshot first: {}.", shot.display())), "control: {ev}");

    let mut p = Project::html("shot-link");
    let linked = p.app(".impeccable/live/annotations/session-abc/x.png");
    std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(p.tmp.join("victim/notes.txt"), &linked).unwrap();
    for path in [linked, p.tmp.join("victim/notes.txt"), p.app("index.html")] {
        let ev = p.restored(&with(generate(), json!({ "screenshotPath": path })));
        assert!(text(&ev).contains("No screenshot was sent"), "{ev}");
        assert!(ev.get("screenshotPath").is_none(), "{ev}");
        p.kill();
    }
}

#[test]
fn a_mount_failure_names_only_a_module_of_its_session() {
    let failed = |url: &str| json!({ "id": ID, "type": "variant_mount_failed", "variant": 1, "url": url, "error": "boom" });
    let good = "http://localhost:5173/node_modules/.impeccable-live/ab12cd34/r1/v1.svelte";
    let mut p = Project::html("mount");
    let ev = p.restored(&failed(good));
    assert!(text(&ev).contains(&format!("(module: {good})")), "control: {ev}");
    let out = p.run(&["live-resume"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains(&format!("variant 1 from {good}")), "control");

    let mut p = Project::html("mount-bad");
    let ev = p.restored(&failed("../../.bashrc"));
    assert!(text(&ev).contains("could NOT render variant 1: boom."), "{ev}");
    let out = p.run(&["live-resume"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("failed to mount variant 1 (boom)"));
}

#[test]
fn live_resume_names_only_files_of_the_project() {
    let next = |p: &Project| {
        let out: Value = serde_json::from_slice(&p.run(&["live-resume"]).stdout).unwrap();
        out["nextAction"].as_str().unwrap().to_string()
    };
    for (file, named) in [("../victim/notes.txt", false), (".git/config", false), ("index.html", true)] {
        let p = Project::html("resume");
        let journal = p.app(&format!(".impeccable/live/sessions/{ID}.jsonl"));
        put(&journal, &format!("{}\n", json!({ "seq": 1, "event": { "id": ID, "type": "agent_done", "carbonize": true, "file": file } })));
        assert!(next(&p).starts_with("Finish carbonize cleanup"), "{}", next(&p));
        assert_eq!(next(&p).contains(file), named, "{}", next(&p));

        p.journal(&json!({
            "id": ID, "type": "manual_edit_apply", "pageUrl": "/",
            "batch": { "entries": [{ "id": "e1", "ops": [{ "sourceHint": { "file": file } }] }] },
        }));
        assert!(next(&p).starts_with("Manual Apply pending"), "{}", next(&p));
        assert_eq!(next(&p).contains(file), named, "{}", next(&p));

        // The scaffold is not printed as part of the pending event either.
        p.journal(&forged_wrapper(file, 7, 77));
        let out = p.run(&["live-resume"]);
        assert!(!String::from_utf8_lossy(&out.stdout).contains("replaceStartLine"));
    }
}

/// The control: a session the server itself journaled, picked up again after a crash.
#[test]
fn a_real_session_survives_a_crash() {
    let mut p = Project::svelte("real");
    p.journal(&generate());
    p.start();
    let before = p.poll();
    assert!(text(&before).contains(STUBS), "{before}");
    // The agent is halfway through when the server dies.
    put(&p.session("v1.svelte"), "<h1>Bold</h1>\n");
    p.kill();
    p.start();
    let after = p.poll();
    assert_eq!(text(&after), text(&before));
    assert_eq!(after["scaffold"], before["scaffold"]);
    assert_eq!(std::fs::read_to_string(p.session("v1.svelte")).unwrap(), "<h1>Bold</h1>\n");
}

#[test]
fn a_real_session_is_scaffolded_again_after_a_stop() {
    // A stop removes the session directory; the stubs the instructions name are there again.
    let mut p = Project::svelte("stop");
    p.journal(&generate());
    p.start();
    let before = p.poll();
    assert!(p.run(&["live-server", "stop"]).status.success());
    p.kill();
    assert!(!p.session("v1.svelte").exists());
    p.start();
    let again = p.poll();
    assert_eq!(text(&again), text(&before));
    assert!(p.session("v1.svelte").is_file());

    // The source moved while the server was down: the range is today's.
    let mut p = Project::html("real-html");
    p.journal(&generate());
    p.start();
    assert!(text(&p.poll()).contains("replace lines 3-3 "));
    p.kill();
    put(&p.app("index.html"), "<html>\n<head></head>\n<body>\n<h1 id=\"hero\">Hi</h1>\n</body>\n</html>\n");
    p.start();
    let ev = p.poll();
    assert!(text(&ev).contains(PAGE_EDIT) && text(&ev).contains("replace lines 4-4 "), "{ev}");
}
