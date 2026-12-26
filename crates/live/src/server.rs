//! Helper-server touchpoints the shared model needs before the server itself
//! (`live-server`) exists: the identity probe roots resolution runs against a
//! recorded server, the `/status` and `/poll` calls status/complete make, and
//! the detached spawn the boot performs.

use crate::paths::read_live_server_info;
use crate::util::Env;
use serde_json::Value;
use std::time::{Duration, Instant};

/// JS: the `node -e` one-liner in roots.mjs `hasLiveServer`: authenticated
/// `GET /status?token=` on 127.0.0.1 answering 200 within `timeout_ms`.
/// Reimplemented natively (no Node spawn).
pub fn probe_status(port: u16, token: &str, timeout_ms: u64) -> bool {
    let url = format!(
        "http://127.0.0.1:{}/status?token={}",
        port,
        crate::util::encode_uri_component(token)
    );
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(timeout_ms))
        .timeout(Duration::from_millis(timeout_ms))
        .build();
    match agent.get(&url).call() {
        Ok(res) => res.status() == 200,
        Err(_) => false,
    }
}

/// JS: `fetch('http://localhost:PORT/status?token=TOKEN')` then `res.json()`;
/// None on any failure or non-2xx, and from a server that does not answer in five seconds: a stopped one would hold the
/// command for ever.
pub fn fetch_status(port: i64, token: &str) -> Option<Value> {
    let url = format!("http://localhost:{}/status?token={}", port, token);
    let res = ureq::get(&url).timeout(std::time::Duration::from_secs(5)).call().ok()?;
    if !(200..300).contains(&res.status()) {
        return None;
    }
    res.into_json::<Value>().ok()
}

/// How long `post_poll` waits for the server.
pub const POLL_REPLY_SECONDS: u64 = 15;

/// What became of a message to the running server.
pub enum Posted {
    Answered(Value),
    /// No server took it: none is there, or it refused the message.
    NotTaken,
    /// It can have arrived: the server did not answer in time, or the connection broke. A server that is only suspended still acts on
    /// it when it goes on, so the caller must not do the same work itself (impeccable#108).
    Unknown,
}

/// JS: `fetch('http://localhost:PORT/poll', { method: 'POST', body })` then `res.json()`.
pub fn post_poll(port: i64, body: &Value) -> Posted {
    let url = format!("http://localhost:{}/poll", port);
    let sent = ureq::post(&url)
        .timeout(Duration::from_secs(POLL_REPLY_SECONDS))
        .set("Content-Type", "application/json")
        .send_string(&serde_json::to_string(body).unwrap_or_default());
    match sent {
        Ok(res) if (200..300).contains(&res.status()) => res.into_json::<Value>().map_or(Posted::Unknown, Posted::Answered),
        Err(ureq::Error::Transport(e)) if e.kind() == ureq::ErrorKind::Io => Posted::Unknown,
        _ => Posted::NotTaken,
    }
}

/// The discard of the server that runs for this project: it also ends the applies (impeccable#132). None if there is no server, and
/// Some(None) if it did not do it. It can wait 10 s for the list.
pub fn post_discard(cwd: &str, env: &Env, page_url: Option<&str>) -> Option<Option<Value>> {
    let (info, _) = read_live_server_info(cwd, env)?;
    let encoded = crate::util::encode_uri_component;
    let page = page_url.map(|url| format!("&pageUrl={}", encoded(url))).unwrap_or_default();
    let url = format!("http://localhost:{}/manual-edit-discard?token={}{page}", info.port?, encoded(&info.token.unwrap_or_default()));
    let answer = ureq::post(&url).timeout(Duration::from_secs(15)).send_string("").ok();
    Some(answer.and_then(|answer| answer.into_json::<Value>().ok()))
}

/// JS: `runScript('live-server.mjs', ['--background'])` from live.mjs: spawn
/// the helper detached and return the `{pid, port, token}` record it prints.
pub fn spawn_detached(cwd: &str, env: &Env) -> Option<Value> {
    spawn_detached_with_args(cwd, env, &[])
}

/// JS: the `--background` branch of live-server.mjs: spawn
/// `<self> live-server <args>` detached (setsid on unix, DETACHED_PROCESS on
/// windows) with ignored stdio, then wait up to 10 s for a `server.json`
/// written by a pid other than ours and return its record.
pub fn spawn_detached_with_args(cwd: &str, env: &Env, child_args: &[String]) -> Option<Value> {
    let exe = std::env::current_exe().ok()?;
    let mut cmd = std::process::Command::new(&exe);
    cmd.arg("live-server")
        .args(child_args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    impeccable_common::proc::detach(&mut cmd);
    let mut child = cmd.spawn().ok()?;
    let own_pid = std::process::id() as i64;
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut result: Option<Value> = None;
    while Instant::now() < deadline {
        if let Some((info, _)) = read_live_server_info(cwd, env) {
            if info.pid != Some(own_pid) {
                result = Some(info.raw);
                break;
            }
        }
        // A child that already exited cannot become ready.
        if let Ok(Some(_)) = child.try_wait() {
            if read_live_server_info(cwd, env).is_none() {
                std::thread::sleep(Duration::from_millis(5));
                if let Some((info, _)) = read_live_server_info(cwd, env) {
                    if info.pid != Some(own_pid) {
                        result = Some(info.raw);
                    }
                }
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    // Detach: never wait on the server (JS `child.unref()`); reap it if it
    // has already exited so no zombie lingers while we finish.
    let _ = child.try_wait();
    result
}
