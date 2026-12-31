//! End-to-end check of the serve-question POST gates (public repo main
//! eaaecbd1 / 2e075dc5: session key + Origin/Host allowlists), mirroring the
//! scenarios of tests/serve-question.test.mjs there.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;

fn raw_request(port: u16, method: &str, target: &str, headers: &[(&str, &str)], body: Option<&str>) -> (u16, String) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    let body = body.unwrap_or("");
    let mut req = format!("{} {} HTTP/1.1\r\n", method, target);
    let mut has_host = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        req.push_str(&format!("{}: {}\r\n", k, v));
    }
    if !has_host {
        req.push_str(&format!("Host: 127.0.0.1:{}\r\n", port));
    }
    req.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body));
    s.write_all(req.as_bytes()).unwrap();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    let text = String::from_utf8_lossy(&out).into_owned();
    let status: u16 = text.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    (status, text)
}

#[test]
fn detached_posts_require_key_and_loopback_host_origin() {
    let dir = std::env::temp_dir().join(format!("impeccable-sq-sec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let payload = r#"{"title":"Choose the visual world","question":"The roll assigned Fillmore Handbill.","options":[{"id":"assigned","label":"Fillmore Handbill","kicker":"THE ROLL"},{"id":"challenger-1","label":"Teletext Service"}],"reroll":true,"steer":true}"#;
    std::fs::write(dir.join("q.json"), payload).unwrap();
    let key = "seckey";
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_impeccable"))
        .args([
            "serve-question",
            "--detached-serve",
            "--key",
            key,
            "--payload",
            "q.json",
            "--no-open",
            "--timeout",
            "60",
        ])
        .current_dir(&dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn serve-question");

    let state_path = dir.join(".impeccable/questions").join(format!("{}.state.json", key));
    let answer_path = dir.join(".impeccable/questions").join(format!("{}.answer.json", key));
    let flip_path = dir.join(".impeccable/questions").join(format!("{}.flip.json", key));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !state_path.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let run = || -> Result<(), String> {
        let state: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&state_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let port = state.get("port").and_then(|p| p.as_u64()).ok_or("no port")? as u16;
        let good_host = format!("127.0.0.1:{}", port);
        let json = ("Content-Type", "application/json");
        let body = r#"{"optionId":"assigned","steer":""}"#;

        // Missing / wrong key: 401, and no answer lands on disk.
        let (st, _) = raw_request(port, "POST", "/answer", &[json], Some(body));
        assert_eq!(st, 401, "no key");
        assert!(!answer_path.exists());
        let (st, _) = raw_request(port, "POST", "/answer?key=wrong", &[json], Some(body));
        assert_eq!(st, 401, "wrong key");

        // Right key but foreign Origin or Host: 403.
        let (st, _) = raw_request(port, "POST", &format!("/answer?key={}", key), &[json, ("Origin", "https://evil.example")], Some(body));
        assert_eq!(st, 403, "evil origin");
        assert!(!answer_path.exists());
        let (st, _) = raw_request(port, "POST", &format!("/answer?key={}", key), &[json, ("Host", &format!("evil.example:{}", port))], Some(body));
        assert_eq!(st, 403, "spoofed host");

        // Heartbeats take the same gate.
        let (st, _) = raw_request(port, "POST", "/heartbeat", &[], None);
        assert_eq!(st, 401, "no-key heartbeat");

        // Foreign or bare Host on a GET: 403 (bare loopback passes on :80 only).
        let (st, _) = raw_request(port, "GET", "/", &[("Host", &format!("evil.example:{}", port))], None);
        assert_eq!(st, 403, "spoofed host GET");
        let (st, _) = raw_request(port, "GET", "/", &[("Host", "127.0.0.1")], None);
        assert_eq!(st, 403, "bare host GET");

        // A target the URL parser rejects: 400.
        let (st, _) = raw_request(port, "GET", "//", &[("Host", &good_host)], None);
        assert_eq!(st, 400, "// target");

        // The page wires the key into every POST it makes.
        let (st, page) = raw_request(port, "GET", "/", &[("Host", &good_host)], None);
        assert_eq!(st, 200, "page GET");
        assert!(page.contains(r#"const KEY = "seckey""#), "page carries the key");
        assert!(page.contains("/answer' + keyQ"));
        assert!(page.contains("/heartbeat' + keyQ"));
        // The page draws no build-path switch (REN-3035), so it never posts a
        // flip; the endpoint keeps its gate for other clients, checked below.
        assert!(!page.contains("/build-path"));

        // The picker is self-contained: system fonts and an outlined SVG
        // wordmark, with no bundled font routes or external stylesheet.
        assert!(!page.contains("@font-face"));
        assert!(page.contains("--ks-font: system-ui,"));
        assert!(page.contains("aria-label=\"Impeccable\""));
        for path in ["/fonts/albert-sans.woff2", "/fonts/alumni-sans.ttf", "/fonts/%2e%2e/q.json"] {
            let (st, _) = raw_request(port, "GET", path, &[], None);
            assert_eq!(st, 404, "no font asset routes");
        }

        // The build-path flip takes the same gate as /answer.
        let flip = r#"{"value":"comp"}"#;
        let (st, _) = raw_request(port, "POST", "/build-path", &[json], Some(flip));
        assert_eq!(st, 401, "no-key flip");
        assert!(!flip_path.exists());
        let (st, _) = raw_request(port, "POST", &format!("/build-path?key={}", key), &[json, ("Origin", "https://evil.example")], Some(flip));
        assert_eq!(st, 403, "evil-origin flip");
        assert!(!flip_path.exists());
        let (st, _) = raw_request(port, "POST", &format!("/build-path?key={}", key), &[json], Some(flip));
        assert_eq!(st, 200, "keyed flip");
        assert!(flip_path.exists(), "flip file written");

        // With the key (and a loopback Origin) the answer lands.
        let (st, _) = raw_request(
            port,
            "POST",
            &format!("/answer?key={}", key),
            &[json, ("Origin", &format!("http://127.0.0.1:{}", port))],
            Some(body),
        );
        assert_eq!(st, 200, "keyed answer");
        let answer = std::fs::read_to_string(&answer_path).map_err(|e| e.to_string())?;
        assert!(answer.contains(r#""optionId":"assigned""#), "answer recorded: {}", answer);
        Ok(())
    };
    let result = run();
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    result.expect("serve-question security scenario");
}

/// impeccable#27: a site can have the browser send any GET, or show the page in a frame. The delivered round then never reached
/// the page that waited for it.
#[test]
fn only_a_keyed_post_takes_the_delivered_round() {
    let dir = std::env::temp_dir().join(format!("impeccable-sq-next-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let round = |title: &str| serde_json::json!({ "title": title, "options": [{ "id": "a", "label": "A" }], "reroll": true }).to_string();
    std::fs::write(dir.join("q.json"), round("First hand")).unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_impeccable"))
        .args(["serve-question", "--detached-serve", "--key", "k", "--payload", "q.json", "--no-open", "--timeout", "60"])
        .current_dir(&dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn serve-question");
    let questions = dir.join(".impeccable/questions");
    let (state, next) = (questions.join("k.state.json"), questions.join("k.next.json"));
    let result = std::panic::catch_unwind(|| {
        wait_for(&state);
        let state: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        let port = state["port"].as_u64().unwrap() as u16;
        let get = |target: &str| raw_request(port, "GET", target, &[], None).1;
        let take = |target: &str, origin: &str| raw_request(port, "POST", target, &[("Origin", origin)], None).0;
        let own = format!("http://127.0.0.1:{port}");
        let first = get("/");
        assert!(first.contains("First hand") && !first.contains("awaitNextRound(false, "), "a page with nothing to wait for");
        assert!(get("/next-status?round=1").contains(r#"{"ready":false}"#));

        std::fs::write(&next, round("Second hand")).unwrap();
        for _ in 0..2 {
            let page = get("/");
            assert!(next.exists(), "a GET leaves the round");
            // What came up in between waits for the round, and long enough.
            assert!(page.contains("First hand") && page.contains("awaitNextRound(false, 600000)") && page.contains("/next-round' + keyQ"));
        }
        assert_eq!((take("/next-round", &own), take("/next-round?key=k", "https://evil.example")), (401, 403));
        assert!(next.exists() && get("/next-status?round=1").contains(r#"{"ready":true}"#));

        assert_eq!(take("/next-round?key=k", &own), 204);
        assert!(!next.exists());
        // Also a page that did not take it itself hears of it, until it shows it.
        assert!(get("/next-status?round=1").contains(r#"{"ready":true}"#));
        assert_eq!(take("/next-round?key=k", &own), 204);
        let second = get("/");
        assert!(second.contains("Second hand") && second.contains("/next-status?round=2") && !second.contains("awaitNextRound(false, "));
        assert!(get("/next-status?round=2").contains(r#"{"ready":false}"#));

        // A tab that still shows the first hand: `a` is a card of this hand too, and another one.
        assert!(second.contains("'round=2'") && second.contains("res.status === 409"));
        let pick = |round: u8| raw_request(port, "POST", &format!("/answer?key=k&round={round}"), &[("Content-Type", "application/json")], Some(r#"{"optionId":"a"}"#)).0;
        assert_eq!(pick(1), 409);
        assert!(!questions.join("k.answer.json").exists());
        assert_eq!(pick(2), 200);
        assert!(questions.join("k.answer.json").exists());
    });
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    result.unwrap();
}

fn wait_for(p: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !p.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// impeccable#133: `--wait` reads the answer file as soon as it is there, so the file is whole from the start, and it is there before the
/// page is told that the choice is recorded.
#[test]
fn an_answer_is_on_disk_and_whole_before_the_200() {
    let dir = std::env::temp_dir().join(format!("impeccable-sq-whole-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("q.json"), r#"{"title":"Pick","options":[{"id":"a","label":"A"},{"id":"b","label":"B"}],"reroll":true,"steer":true}"#).unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_impeccable"))
        .args(["serve-question", "--detached-serve", "--key", "k", "--payload", "q.json", "--no-open", "--timeout", "60"])
        .current_dir(&dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn serve-question");
    let questions = dir.join(".impeccable/questions");
    let (state, answer) = (questions.join("k.state.json"), questions.join("k.answer.json"));
    let result = std::panic::catch_unwind(|| {
        wait_for(&state);
        let state: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
        let port = state["port"].as_u64().unwrap() as u16;
        // A re-roll keeps the server open for the next answer.
        let post = |steer: &str| {
            let body = serde_json::json!({ "optionId": "reroll", "steer": steer }).to_string();
            raw_request(port, "POST", "/answer?key=k", &[("Content-Type", "application/json")], Some(&body)).0
        };
        let steer = |path: &Path| serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(path).unwrap()).unwrap()["steer"].clone();

        // No wait: the 200 says that it is there.
        assert_eq!(post("first"), 200);
        assert_eq!(steer(&answer), "first");

        // Whoever has the file open keeps a whole one: a new answer takes its place and is not written into it.
        let open = dir.join("open.json");
        std::fs::hard_link(&answer, &open).unwrap();
        assert_eq!(post("second"), 200);
        assert_eq!((steer(&open), steer(&answer)), ("first".into(), "second".into()));

        // A choice that cannot be written is not said to be recorded.
        std::fs::remove_file(&answer).unwrap();
        std::fs::create_dir(&answer).unwrap();
        assert_eq!(post("lost"), 500);
        // The server is still there for the next one.
        std::fs::remove_dir(&answer).unwrap();
        assert_eq!(post("third"), 200);
        assert_eq!(steer(&answer), "third");
    });
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
    result.unwrap();
}
