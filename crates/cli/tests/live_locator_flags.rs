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
    c.args(args).current_dir(app).env("IMPECCABLE_LIVE_COPY_AGENT", "off");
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
