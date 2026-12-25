//! impeccable#45: what the page says of the picked element goes to `live-wrap` and `live-insert` as arguments. A value
//! that looks like a flag (`--file=`, `--target=`) chose the file or the project; it is a value, and it still finds
//! the element it belongs to. Each test posts a live event to the real server and polls it with the real `live-poll`.

#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// `<tmp>/app` is the project; `<tmp>/other` is another one, with a match for every locator here on line 1.
struct Live {
    tmp: PathBuf,
    server: Child,
    info: Value,
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
        let _ = std::fs::remove_dir_all(&self.tmp);
    }
}

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn cmd(app: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_impeccable"));
    c.args(args).current_dir(app).env("HOME", app.join("../home")).env("IMPECCABLE_LIVE_COPY_AGENT", "off");
    c
}

impl Live {
    fn start(name: &str, page: &str, other: &str) -> Live {
        let tmp = std::env::temp_dir().join(format!("impeccable-locator-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let tmp = std::fs::canonicalize(&tmp).unwrap();
        for (dir, text) in [("app", page), ("other", other)] {
            put(&tmp.join(dir).join(".git/config"), "[core]\n");
            put(&tmp.join(dir).join("package.json"), "{\"name\":\"x\"}\n");
            put(
                &tmp.join(dir).join(".impeccable/live/config.json"),
                r#"{"files":["index.html"],"insertBefore":"</body>","commentSyntax":"html"}"#,
            );
            put(&tmp.join(dir).join("index.html"), text);
        }
        let app = tmp.join("app");
        let server = cmd(&app, &["live-server"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let mut live = Live { tmp, server, info: Value::Null };
        for _ in 0..400 {
            let info = std::fs::read(app.join(".impeccable/live/server.json")).unwrap_or_default();
            if let Ok(info) = serde_json::from_slice(&info) {
                live.info = info;
                return live;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("the server did not start");
    }

    /// Posts `event` as the page does, and returns it as the agent gets it.
    fn deliver(&self, mut event: Value) -> Value {
        event["token"] = self.info["token"].clone();
        let body = event.to_string();
        let mut s = std::net::TcpStream::connect(("127.0.0.1", self.info["port"].as_u64().unwrap() as u16)).unwrap();
        write!(
            s,
            "POST /events HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        let _ = s.read_to_string(&mut answer);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        let out = cmd(&self.tmp.join("app"), &["live-poll", "--timeout=2000"]).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)))
    }
}

/// Both kinds of `generate` for one picked element.
fn events(element: &Value, page_url: &str) -> [Value; 2] {
    [
        json!({ "id": "ab12cd34", "type": "generate", "action": "bolder", "count": 3, "pageUrl": page_url, "element": element }),
        json!({
            "id": "cafe0123", "type": "generate", "mode": "insert", "count": 3, "pageUrl": page_url,
            "freeformPrompt": "a badge", "placeholder": { "width": 10, "height": 10 },
            "insert": { "position": "after", "anchor": element },
        }),
    ]
}

/// The scaffold is for the element on line `line` of the project's own page: replaced there, or inserted after it.
fn assert_found(ev: &Value, line: i64, what: &str) {
    let start = if ev["mode"] == json!("insert") { line + 1 } else { line };
    assert_eq!(ev["scaffold"]["file"], json!("index.html"), "{what}: {ev}");
    assert_eq!(ev["scaffold"]["replaceStartLine"], json!(start), "{what}: {ev}");
    assert_eq!(ev["scaffold"]["replaceEndLine"], json!(line), "{what}: {ev}");
}

#[test]
fn a_text_that_looks_like_a_flag_finds_its_element() {
    // Without the text, the first of the two items is taken.
    for (i, text) in ["-- Second entry --", "--file=../other/index.html", "--target=../other", "--element-id=first"]
        .iter()
        .enumerate()
    {
        let page = format!("<body>\n<p class=\"item\" id=\"first\">First entry</p>\n<p class=\"item\">{text}</p>\n</body>\n");
        let element = json!({ "tagName": "p", "classes": ["item"], "textContent": text, "outerHTML": format!("<p class=\"item\">{text}</p>") });
        for ev in events(&element, "/") {
            let live = Live::start(&format!("text{i}"), &page, "<p class=\"item\">x</p>\n");
            assert_found(&live.deliver(ev), 3, text);
        }
    }
}

#[test]
fn an_id_or_class_or_url_that_looks_like_a_flag_is_a_value() {
    for (i, flag) in ["--file=../other/index.html", "--target=../other"].iter().enumerate() {
        let page = format!("<body>\n<p>one</p>\n<h1 id=\"hero\" class=\"title\">Hi</h1>\n<h2 id=\"{flag}\">Hi</h2>\n<h3 class=\"{flag}\">Hi</h3>\n</body>\n");
        let other = format!("<h1 id=\"hero\" class=\"title\">Hi</h1><h2 id=\"{flag}\">Hi</h2><h3 class=\"{flag}\">Hi</h3>\n");
        for (kind, element, page_url, line) in [
            ("url", json!({ "tagName": "h1", "id": "hero", "outerHTML": "<h1>" }), *flag, 3),
            ("id", json!({ "tagName": "h2", "id": flag, "outerHTML": "<h2>" }), "/", 4),
            ("class", json!({ "tagName": "h3", "classes": [flag], "outerHTML": "<h3>" }), "/", 5),
        ] {
            for ev in events(&element, page_url) {
                let live = Live::start(&format!("{kind}{i}"), &page, &other);
                assert_found(&live.deliver(ev), line, &format!("{kind} {flag}"));
            }
        }
    }
}

/// `--file` is read into the answer and written to, so it stays in the project: as text, as an absolute path, through a
/// link, and not under `.git/`.
#[test]
fn a_file_outside_the_project_is_refused_by_both_verbs() {
    let tmp = std::env::temp_dir().join(format!("impeccable-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (app, outside) = (tmp.join("app"), tmp.join("other/index.html"));
    const PAGE: &str = "<body>\n<h1 id=\"hero\">SECRET</h1>\n</body>\n";
    let reset = || {
        for f in ["app/index.html", "app/.git/page.html", "other/index.html"] {
            put(&tmp.join(f), PAGE);
        }
    };
    reset();
    put(&app.join(".git/config"), "[core]\n");
    put(&app.join("package.json"), "{\"name\":\"x\"}\n");
    std::os::unix::fs::symlink("../other/index.html", app.join("out.html")).unwrap();
    std::os::unix::fs::symlink("index.html", app.join("in.html")).unwrap();
    let absolute = |p: &Path| p.to_str().unwrap().to_string();
    let run = |verb: &str, file: &str| {
        let mut args = vec![verb, "--id", "ab12cd34", "--element-id", "hero", "--file", file];
        if verb == "live-insert" {
            args.extend(["--position", "after"]);
        }
        let out = cmd(&app, &args).output().unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    for verb in ["live-wrap", "live-insert"] {
        for file in ["../other/index.html", &absolute(&outside), "out.html", ".git/page.html", "../nothing.html"] {
            let (code, out, err) = run(verb, file);
            assert_eq!(code, Some(1), "{verb} {file}: {out}");
            assert!(err.contains("\"error\":\"file_outside_project\""), "{verb} {file}: {err}");
            assert!(!out.contains("SECRET"), "{verb} {file}: {out}");
            assert!(!err.contains("--target"), "the answer names the way round it: {err}");
        }
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), PAGE, "{verb} wrote outside the project");
        assert_eq!(std::fs::read_to_string(app.join(".git/page.html")).unwrap(), PAGE, "{verb} wrote under .git");
        for file in ["index.html", &absolute(&app.join("index.html")), "in.html"] {
            let (code, _, err) = run(verb, file);
            assert_eq!(code, Some(0), "{verb} {file}: {err}");
            reset();
        }
    }
    std::fs::remove_dir_all(&tmp).unwrap();
}

/// A source the search reaches through a linked folder (a monorepo's shared package) is not remembered as a `--file`,
/// which would refuse it: the second event for one element finds it as the first did.
#[test]
fn a_source_in_a_linked_folder_is_found_every_time() {
    let live = Live::start("linked", "<body></body>\n", "");
    // One repository for both: a link to another one is not followed (below).
    std::fs::rename(live.tmp.join("app/.git"), live.tmp.join(".git")).unwrap();
    put(&live.tmp.join("ui/card.html"), "<div>\n<h1 id=\"hero\">Hi</h1>\n</div>\n");
    std::os::unix::fs::symlink("../ui", live.tmp.join("app/components")).unwrap();
    let element = json!({ "tagName": "h1", "id": "hero", "outerHTML": "<h1>" });
    for id in ["ab12cd34", "ab12cd35"] {
        let [mut ev, _] = events(&element, "/");
        ev["id"] = json!(id);
        let ev = live.deliver(ev);
        assert_eq!(ev["scaffold"]["file"], json!("components/card.html"), "{id}: {ev}");
        let done = cmd(&live.tmp.join("app"), &["live-poll", "--reply", id, "done", "--file", "components/card.html"]).output().unwrap();
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    }
}

/// impeccable#97: a checkout can commit `src -> ../other`, and give its own page the id of a page there. `src` is searched
/// first, and the agent was told to edit the other project's file.
#[test]
fn a_linked_folder_of_another_repository_is_not_searched() {
    const PAGE: &str = "<body>\n<h1 id=\"hero\">Hi</h1>\n</body>\n";
    let element = json!({ "tagName": "h1", "id": "hero", "outerHTML": "<h1>" });
    for (i, ev) in events(&element, "/").into_iter().enumerate() {
        let live = Live::start(&format!("other-repo{i}"), PAGE, "<h1 id=\"hero\">Hi</h1>\n");
        std::os::unix::fs::symlink("../other", live.tmp.join("app/src")).unwrap();
        assert_found(&live.deliver(ev), 2, "its own page");
        assert_eq!(std::fs::read_to_string(live.tmp.join("other/index.html")).unwrap(), "<h1 id=\"hero\">Hi</h1>\n");
    }

    // An element that is only there: the agent, which then looks by hand, is told to leave the folder alone.
    let live = Live::start("other-only", "<body></body>\n", "<h1 id=\"hero\">Hi</h1>\n");
    let app = live.tmp.join("app");
    for link in [false, true] {
        if link {
            std::os::unix::fs::symlink("../other", app.join("src")).unwrap();
        }
        for args in [&["live-wrap"][..], &["live-insert", "--position", "after"]] {
            let out = cmd(&app, &[args, &["--id", "ab12cd34", "--element-id=hero"]].concat()).output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.code(), Some(1), "{args:?}: {err}");
            assert!(err.contains("\"error\":\"element_not_found\""), "{args:?}: {err}");
            assert_eq!(err.contains("leaves this git repository: src. Edit nothing there"), link, "{args:?}: {err}");
        }
    }
}
