//! JS: live/source-lock.mjs. Per-source-file lock under
//! `<live>/locks/<sha256(abs)[:24]>.lock`, created `wx`, stale when its
//! owner pid is gone (or unreadable and older than 60 s), retried every
//! `retryMs` until `waitMs`, then `source_locked`.

use crate::paths::live_dir;
use crate::util::{jsp, now_ms, pid_reachable, sha256_hex, Env};
use serde_json::{json, Value};
use std::io::Write;

const UNREADABLE_LOCK_STALE_MS: f64 = 60_000.0;

/// A thrown lock error: `source_locked` (`code: 'SOURCE_LOCKED'`) on
/// contention, or the message of the fs error the JS would have rethrown.
#[derive(Debug)]
pub struct SourceLocked {
    pub message: String,
}

/// The path that a file has whichever links lead to it. What does not exist yet is added to its nearest folder that does.
fn real_path(path: &str) -> String {
    let path = std::path::Path::new(path);
    let real = path.ancestors().find_map(|at| Some((std::fs::canonicalize(at).ok()?, path.strip_prefix(at).ok()?)));
    match real {
        // Joining nothing adds a separator.
        Some((real, rest)) if rest.as_os_str().is_empty() => real,
        Some((real, rest)) => real.join(rest),
        None => path.to_path_buf(),
    }
    .to_string_lossy()
    .into_owned()
}

/// JS: sourceLockPath(file, cwd), but of the real path: a project reached by two paths had two locks for one file (impeccable#138).
pub fn source_lock_path(file: &str, cwd: &str, env: &Env) -> String {
    let digest = sha256_hex(&real_path(&jsp::resolve(cwd, &[file])));
    jsp::join(&[
        &live_dir(cwd, env),
        "locks",
        &format!("{}.lock", &digest[..24]),
    ])
}

fn read_lock(lock_path: &str) -> Option<Value> {
    let text = std::fs::read_to_string(lock_path).ok()?;
    serde_json::from_str(&text).ok()
}

/// JS: clearStaleLock(lockPath). Between the look at a stale lock and its removal another waiter could remove it and make its own,
/// which was then removed in its place (impeccable#65). So one waiter at a time does both, under a lock of the system, which
/// ends with its process: on a file of its own, that stays. A checkout can commit a link there, and two waiters that both took it away
/// each had a file of their own (impeccable#132): so it is left, and they take the folder of the locks in its place.
fn clear_stale_lock(lock_path: &str) {
    if !is_stale(lock_path, pid_reachable) {
        return;
    }
    #[cfg(unix)]
    let judge = {
        use std::os::unix::fs::OpenOptionsExt;
        let own = std::fs::OpenOptions::new().create(true).truncate(false).write(true).custom_flags(libc::O_NOFOLLOW).open(format!("{lock_path}.judge"));
        own.or_else(|_| std::fs::File::open(jsp::dirname(lock_path)))
    };
    #[cfg(not(unix))]
    let judge = {
        let judge = format!("{lock_path}.judge");
        if std::path::Path::new(&judge).is_symlink() {
            let _ = std::fs::remove_file(&judge); // Of a checkout: it would make a file where it leads.
        }
        std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(judge)
    };
    if let Ok(judge) = &judge {
        if matches!(judge.try_lock(), Err(std::fs::TryLockError::WouldBlock)) {
            return;
        }
    }
    if is_stale(lock_path, pid_reachable) {
        let _ = std::fs::remove_file(lock_path);
    }
}

fn is_stale(lock_path: &str, reachable: impl Fn(i64) -> bool) -> bool {
    let read = || std::fs::read_to_string(lock_path).ok();
    let text = read();
    match text.as_ref().and_then(|t| serde_json::from_str::<Value>(t).ok()) {
        None => match std::fs::metadata(lock_path) {
            Ok(meta) => {
                let mtime = meta
                    .modified()
                    .ok()
                    .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs_f64() * 1000.0)
                    .unwrap_or(0.0);
                now_ms() - mtime > UNREADABLE_LOCK_STALE_MS
            }
            Err(_) => false,
        },
        // JS: typeof held.pid === 'number' && isLiveServerPidReachable(pid)
        // Its holder can also have given it back and ended since the read. Then what is there now is of somebody else.
        Some(held) => !held.get("pid").and_then(|p| p.as_f64()).is_some_and(|pid| reachable(pid as i64)) && read() == text,
    }
}

/// JS: releaseOwnLock(lockPath, token)
fn release_own_lock(lock_path: &str, token: &str) {
    if let Some(held) = read_lock(lock_path) {
        if held.get("token").and_then(|t| t.as_str()) != Some(token) {
            return;
        }
    }
    let _ = std::fs::remove_file(lock_path);
}

/// Also when what it was held for panics: the process lives on, so nobody would take the lock for stale.
struct Held<'a>(&'a str, &'a str);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        release_own_lock(self.0, self.1);
    }
}

fn random_uuid() -> String {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut x = (t as u64) ^ ((std::process::id() as u64) << 32) ^ 0x9E37_79B9_7F4A_7C15;
    let mut words = [0u64; 2];
    for w in words.iter_mut() {
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
        x ^= x >> 33;
        x = x.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
        x ^= x >> 33;
        *w = x;
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    }
    let hi = words[0];
    let lo = words[1];
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        (hi >> 32) as u32,
        ((hi >> 16) & 0xffff) as u16,
        (hi & 0xfff) as u16,
        (((lo >> 48) & 0x3fff) | 0x8000) as u16,
        lo & 0xffff_ffff_ffff
    )
}

/// JS: withSourceLockSync(file, owner, fn, { cwd, waitMs, retryMs })
pub fn with_source_lock<T>(
    file: &str,
    owner: &str,
    cwd: &str,
    env: &Env,
    wait_ms: f64,
    f: impl FnOnce() -> T,
) -> Result<T, SourceLocked> {
    // impeccable#116: again at each lock, as a server runs for hours.
    if let Some(at) = crate::roots::linked_state(cwd, env) {
        return Err(SourceLocked { message: format!("{at} is a link or not a folder") });
    }
    let retry_ms: f64 = 5.0;
    let lock_path = source_lock_path(file, cwd, env);
    if let Some(parent) = std::path::Path::new(&lock_path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let deadline = now_ms() + wait_ms.max(0.0);
    let token = random_uuid();
    loop {
        clear_stale_lock(&lock_path);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(mut fd) => {
                let payload = json!({
                    "owner": owner,
                    "token": token,
                    "pid": std::process::id(),
                    "at": now_ms() as i64,
                    "file": jsp::resolve(cwd, &[file]),
                });
                // Without its text it would count as stale after a minute, also while it is held.
                if let Err(e) = fd.write_all(format!("{}\n", payload).as_bytes()) {
                    let _ = std::fs::remove_file(&lock_path);
                    return Err(SourceLocked { message: e.to_string() });
                }
                break;
            }
            Err(e) => {
                if e.kind() != std::io::ErrorKind::AlreadyExists {
                    // JS rethrows other errors as-is.
                    return Err(SourceLocked {
                        message: e.to_string(),
                    });
                }
                if now_ms() >= deadline {
                    return Err(SourceLocked {
                        message: "source_locked".to_string(),
                    });
                }
                let remaining = deadline - now_ms();
                let sleep = retry_ms.min(remaining).max(1.0);
                std::thread::sleep(std::time::Duration::from_millis(sleep as u64));
            }
        }
    }
    let _held = Held(&lock_path, &token);
    Ok(f())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn project(name: &str) -> (std::path::PathBuf, String, Env) {
        let tmp = std::env::temp_dir().join(format!("impeccable-lock-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join(".git")).unwrap();
        let cwd = tmp.to_string_lossy().into_owned();
        (tmp, cwd, Env::new())
    }

    /// impeccable#65: after a crash two waiters held the lock at once, and one lost the edit of the other.
    #[test]
    fn one_waiter_at_a_time_gets_a_lock_that_a_crash_left() {
        let (tmp, cwd, env) = project("stale");
        let mut gone = std::process::Command::new("true").spawn().unwrap();
        let pid = gone.id();
        gone.wait().unwrap();
        let lock_path = source_lock_path("a.json", &cwd, &env);
        std::fs::create_dir_all(std::path::Path::new(&lock_path).parent().unwrap()).unwrap();
        let count = tmp.join("a.json");
        for round in 0..150 {
            std::fs::write(&count, "0").unwrap();
            std::fs::write(&lock_path, json!({ "token": "t", "pid": pid }).to_string()).unwrap();
            let start = std::sync::Barrier::new(8);
            std::thread::scope(|s| {
                for _ in 0..8 {
                    s.spawn(|| {
                        start.wait();
                        with_source_lock("a.json", "test", &cwd, &env, 20_000.0, || {
                            let n: u32 = std::fs::read_to_string(&count).unwrap().parse().unwrap();
                            std::thread::yield_now();
                            std::fs::write(&count, (n + 1).to_string()).unwrap();
                        })
                        .unwrap();
                    });
                }
            });
            assert_eq!(std::fs::read_to_string(&count).unwrap(), "8", "round {round}");
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// Between the read of the lock and the look for its process, the holder gives it back and ends, and another one takes it.
    #[test]
    fn a_lock_that_changed_hands_is_not_stale() {
        let (tmp, _, _) = project("hands");
        let lock = tmp.join("a.lock");
        let of = |token: &str| json!({ "token": token, "pid": 1 }).to_string();
        std::fs::write(&lock, of("first")).unwrap();
        let next = |_| std::fs::write(&lock, of("second")).is_err();
        assert!(!is_stale(lock.to_str().unwrap(), next));
        assert!(is_stale(lock.to_str().unwrap(), |_| false), "control");
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// impeccable#92: a checkout can commit a link at the file that the waiters lock.
    #[test]
    fn a_link_at_the_judge_makes_no_file_outside() {
        let (tmp, cwd, env) = project("judge");
        let lock_path = source_lock_path("a.json", &cwd, &env);
        std::fs::create_dir_all(std::path::Path::new(&lock_path).parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(tmp.join("outside"), format!("{lock_path}.judge")).unwrap();
        std::fs::write(&lock_path, json!({ "token": "t" }).to_string()).unwrap();
        assert!(with_source_lock("a.json", "test", &cwd, &env, 1_000.0, || ()).is_ok());
        assert!(!tmp.join("outside").exists());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// impeccable#138: by the real path and by a link to the project, for a file that is there and for one that is not.
    #[test]
    fn a_file_has_one_lock_whichever_path_leads_to_it() {
        let (tmp, cwd, env) = project("two-paths");
        let by_link = format!("{cwd}-link");
        let _ = std::fs::remove_file(&by_link);
        std::os::unix::fs::symlink(&cwd, &by_link).unwrap();
        std::fs::write(tmp.join("styles.css"), "p {}").unwrap();
        for file in ["styles.css", "not/there.css"] {
            let in_the_link = format!("{by_link}/{file}");
            with_source_lock(&format!("{cwd}/{file}"), "test", &cwd, &env, 0.0, || {
                assert_eq!(with_source_lock(&in_the_link, "test", &by_link, &env, 0.0, || ()).unwrap_err().message, "source_locked");
                assert!(with_source_lock("other.css", "test", &by_link, &env, 0.0, || ()).is_ok(), "control");
            })
            .unwrap();
            assert!(with_source_lock(&in_the_link, "test", &by_link, &env, 0.0, || ()).is_ok(), "control");
        }
        std::fs::remove_file(&by_link).unwrap();
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn a_panic_gives_the_lock_back() {
        let (tmp, cwd, env) = project("panic");
        let failed = std::panic::catch_unwind(|| with_source_lock("a.json", "test", &cwd, &env, 0.0, || panic!("in the lock")));
        assert!(failed.is_err());
        assert!(with_source_lock("a.json", "test", &cwd, &env, 0.0, || ()).is_ok());
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}
