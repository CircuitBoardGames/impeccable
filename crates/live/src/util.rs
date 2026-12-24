//! Small helpers the live modules share on top of `impeccable_context::{jsp,
//! util}`: raw-order readdir, a pid liveness probe, JS `Date.parse` for ISO
//! stamps, base64, sha256, `encodeURIComponent`.

pub use impeccable_context::jsp;
pub use impeccable_context::util::{
    exists, is_dir, is_file, iso_now, json_compact, json_pretty, now_ms, safe_read, Env,
};
use serde_json::{Map, Value};

/// A directory entry as `readdirSync(dir, { withFileTypes: true })` reports
/// it: a symlink is neither a directory nor a file.
pub struct RawDirEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_file: bool,
    pub is_symlink: bool,
}

/// `readdirSync(dir, { withFileTypes: true })`. Node does not sort, and
/// several live outputs (glob expansion, the drift scan, source-candidate
/// lists) depend on the order, so this pins it: entries come back sorted by
/// name bytes, which is the order macOS returned them in when every golden
/// was recorded. Linux file systems return hash order, and without the sort
/// the same walk produced a different candidate list there.
pub fn read_dir_raw(dir: &str) -> Option<Vec<RawDirEntry>> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut out = Vec::new();
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let ft = e.file_type().ok();
        let (is_dir, is_file, is_symlink) = match ft {
            Some(t) if t.is_symlink() => (false, false, true),
            Some(t) => (t.is_dir(), t.is_file(), false),
            None => (false, false, false),
        };
        out.push(RawDirEntry {
            name,
            is_dir,
            is_file,
            is_symlink,
        });
    }
    out.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    Some(out)
}

/// `readdirSync(dir)` names, sorted like [`read_dir_raw`].
pub fn read_dir_names_raw(dir: &str) -> Option<Vec<String>> {
    read_dir_raw(dir).map(|v| v.into_iter().map(|e| e.name).collect())
}

/// `fs.readdirSync(dir).length` or None when unreadable.
pub fn dir_entry_count(dir: &str) -> Option<usize> {
    std::fs::read_dir(dir).ok().map(|rd| rd.count())
}

/// `process.kill(pid, 0)`: `Ok(())` when the signal could be sent, otherwise
/// the errno name (`ESRCH`, `EPERM`, ...). Shared with the other crates.
pub use impeccable_common::proc::{kill0, pid_reachable};

/// `Date.parse(s)` for the ISO 8601 forms these scripts write
/// (`YYYY-MM-DDTHH:MM:SS(.sss)Z`, an optional `±HH:MM` offset, or a bare
/// date). Anything else is NaN (`None`).
pub fn date_parse_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |from: usize, len: usize| -> Option<i64> {
        if b.len() < from + len {
            return None;
        }
        let mut v: i64 = 0;
        for &c in &b[from..from + len] {
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + (c - b'0') as i64;
        }
        Some(v)
    };
    let y = num(0, 4)?;
    if b.get(4) != Some(&b'-') {
        return None;
    }
    let mo = num(5, 2)?;
    if b.get(7) != Some(&b'-') {
        return None;
    }
    let d = num(8, 2)?;
    let (mut h, mut mi, mut sec, mut ms) = (0i64, 0i64, 0i64, 0i64);
    let mut offset_min = 0i64;
    let mut i = 10;
    if b.len() > 10 {
        if b[10] != b'T' && b[10] != b' ' {
            return None;
        }
        h = num(11, 2)?;
        if b.get(13) != Some(&b':') {
            return None;
        }
        mi = num(14, 2)?;
        i = 16;
        if b.get(16) == Some(&b':') {
            sec = num(17, 2)?;
            i = 19;
            if b.get(19) == Some(&b'.') {
                let mut j = 20;
                let mut frac = String::new();
                while j < b.len() && b[j].is_ascii_digit() {
                    frac.push(b[j] as char);
                    j += 1;
                }
                if frac.is_empty() {
                    return None;
                }
                let mut f3 = frac.clone();
                f3.truncate(3);
                while f3.len() < 3 {
                    f3.push('0');
                }
                ms = f3.parse().ok()?;
                i = j;
            }
        }
        if i < b.len() {
            match b[i] {
                b'Z' => {
                    i += 1;
                }
                b'+' | b'-' => {
                    let sign = if b[i] == b'-' { -1 } else { 1 };
                    let oh = num(i + 1, 2)?;
                    if b.get(i + 3) != Some(&b':') {
                        return None;
                    }
                    let om = num(i + 4, 2)?;
                    offset_min = sign * (oh * 60 + om);
                    i += 6;
                }
                _ => return None,
            }
        }
        // JS treats a date-time string without an offset as local time; the
        // stamps this code base writes always carry `Z`.
    }
    if i != b.len() {
        return None;
    }
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 24 || mi > 59 || sec > 59 {
        return None;
    }
    let days = days_from_civil(y, mo as u32, d as u32);
    Some(((days * 86400 + h * 3600 + mi * 60 + sec) * 1000 + ms) - offset_min * 60_000)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe as i64 - 719468
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `Buffer.from(s, 'utf-8').toString('base64')`
pub fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[((n >> 18) & 63) as usize] as char);
        out.push(B64[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(B64[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(B64[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// `Buffer.from(s, 'base64').toString('utf-8')`: Node is lenient (skips
/// non-alphabet bytes, stops at the first `=`).
pub fn base64_decode(input: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in input.bytes() {
        if c == b'=' {
            break;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => continue,
        } as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    out
}

/// hex sha256 of a string.
pub fn sha256_hex(input: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(input.as_bytes());
    let out = h.finalize();
    let mut s = String::with_capacity(64);
    for b in out {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

/// JS `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        let keep = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// JS `RegExp` escaping (`/[.*+?^${}()|[\]\\]/g`).
pub fn escape_regex(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if ".*+?^${}()|[]\\".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `path.relative(a, b).split(path.sep).join('/')` (posix: no change).
pub fn rel_fwd(from: &str, to: &str) -> String {
    jsp::to_posix(&jsp::relative("/", from, to))
}

/// `insideOrEqual` as roots.mjs defines it.
pub fn inside_or_equal(candidate: &str, root: &str) -> bool {
    let rel = jsp::relative("/", root, candidate);
    rel.is_empty() || (!rel.starts_with("..") && !jsp::is_absolute(&rel))
}

/// journal.mjs `insideProject`: strictly inside (not equal).
pub fn inside_project(cwd: &str, abs: &str) -> bool {
    let rel = jsp::relative("/", cwd, abs);
    !rel.is_empty() && !rel.starts_with("..") && !jsp::is_absolute(&rel)
}

/// `path.posix.normalize`
pub fn posix_normalize(p: &str) -> String {
    jsp::posix::normalize(p)
}

pub fn write_file(path: &str, content: &str) -> std::io::Result<()> {
    if let Some(parent) = std::path::Path::new(path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, content)
}

/// Write a file that holds a secret, readable by its owner only (deepsec impeccable#44): the live
/// server's token in `server.json` guards `/source` and the manual-edit routes. On Unix the content
/// goes to a temp file created 0600 (`create_new`, which also refuses a symlink planted at that name)
/// and is renamed over `path`. So an older world-readable file is replaced rather than rewritten with
/// its old mode, and the token never sits in a wider file. A stale temp of the same name, left by a
/// killed process whose pid came back, is removed first. The parent directory is made 0700 as well,
/// best effort and only when it is a real directory: a symlinked, shared or foreign-owned parent is left
/// as it is and the write still happens. Elsewhere it is an ordinary atomic write.
pub fn write_secret_file(path: &str, content: &str) -> std::io::Result<()> {
    write_secret_file_with(path, |_| content.to_string())
}

/// The same, for a content that says which file it is in: `content` is given the file that is renamed to `path`.
pub fn write_secret_file_with(path: &str, content: impl Fn(&std::path::Path) -> String) -> std::io::Result<()> {
    let target = std::path::Path::new(path);
    if let Some(parent) = target.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        if std::fs::symlink_metadata(parent).is_ok_and(|m| m.is_dir()) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let tmp = format!(
            "{path}.{}-{}.tmp",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let _ = std::fs::remove_file(&tmp);
        let written = (|| {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            f.write_all(content(std::path::Path::new(&tmp)).as_bytes())?;
            f.sync_all()?;
            drop(f);
            std::fs::rename(&tmp, target)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }
    #[cfg(not(unix))]
    {
        replace_file(target, &content(target))
    }
}

pub fn write_file_no_mkdir(path: &str, content: &str) -> std::io::Result<()> {
    std::fs::write(path, content)
}

/// Replace `path`'s content in one step: write a temp file beside it, then
/// rename it over `path`. `std::fs::write` truncates first, so a write that
/// fails partway (disk full, quota, EIO) leaves the file cut short; here a
/// failed write leaves `path` exactly as it was and removes the temp file.
/// Where no temp file can be made or renamed, an existing file is written in its place: see [`write_over`].
/// A symlink is followed, so its target is replaced, as `fs::write` would,
/// and an existing file keeps its permissions.
pub fn write_file_atomic(path: &str, content: &str) -> std::io::Result<()> {
    let path = std::path::Path::new(path);
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let replaced = replace_file(&target, content);
    // No second file can be made beside it, its name has no room for a longer one, or it is a mount of its own: it can still be
    // written.
    use std::io::ErrorKind::{InvalidFilename, PermissionDenied, ReadOnlyFilesystem, ResourceBusy};
    match replaced {
        Err(e) if matches!(e.kind(), PermissionDenied | InvalidFilename | ReadOnlyFilesystem | ResourceBusy) && target.is_file() => {
            write_over(&target, content.as_bytes())
        }
        other => other,
    }
}

/// For a rollback: `content` in a file that is there or not, in its place, so that one that nobody may write stays as it is.
pub fn write_back(path: &str, content: &[u8]) -> std::io::Result<()> {
    let path = std::path::Path::new(path);
    if path.is_file() {
        return write_over(path, content);
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(path, content)
}

/// Writes a file in its place, and puts the old text back if that fails: the disk can be full. So nothing is cut off before the new
/// text is there, and on most file systems the old one still has its room. Where it has not (copy on write), and after a crash half
/// way, the file is a mix of both; the error of the first says so.
fn write_over(target: &std::path::Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::{Seek, Write};
    let before = std::fs::read(target)?;
    let mut file = std::fs::OpenOptions::new().write(true).open(target)?;
    let written = file.write_all(content).and_then(|()| file.set_len(content.len() as u64)).and_then(|()| file.sync_all());
    let Err(e) = written else {
        return Ok(());
    };
    let back = file.rewind().and_then(|()| file.write_all(&before));
    // Also when that stopped: what comes after it was never written over.
    let _ = file.set_len(before.len() as u64);
    if back.is_err() && std::fs::read(target).ok().as_ref() != Some(&before) {
        return Err(std::io::Error::other(format!("{e}, and the text from before could not be put back: the file is a mix of both")));
    }
    Err(e)
}

/// impeccable#116: write `<root>/<rel>`, a file of the live state. A checkout can commit a link there, or on a folder of
/// `rel`, and a plain write then went over a file outside the project. A link at the file is replaced, not followed;
/// under a folder that is a link nothing is written.
pub fn write_state_file(root: &str, rel: &str, content: &str) -> std::io::Result<()> {
    let dir = jsp::dirname(rel);
    if !crate::svelte_component::session_root_inside(root, &dir) {
        return Err(std::io::Error::other(format!("{dir} is a link or not a folder")));
    }
    std::fs::create_dir_all(jsp::join(&[root, &dir]))?;
    replace_file(std::path::Path::new(&jsp::join(&[root, rel])), content)
}

/// Renames a new file with `content` over `target`. If that is a link, the link goes and what it leads to stays.
fn replace_file(target: &std::path::Path, content: &str) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    let dir = match target.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{}.{}-{}.tmp",
        name,
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        if let Some(meta) = std::fs::symlink_metadata(target).ok().filter(|m| m.is_file()) {
            f.set_permissions(meta.permissions())?;
        }
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, target)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

pub fn read_json(path: &str) -> Option<Value> {
    let text = safe_read(path)?;
    serde_json::from_str::<Value>(&text).ok()
}

pub fn obj() -> Map<String, Value> {
    Map::new()
}

/// `console.log(x)`: x + '\n' on stdout.
pub fn println(io: &mut impeccable_common::Io, s: &str) {
    io.out(s);
    io.out("\n");
}

pub fn eprintln(io: &mut impeccable_common::Io, s: &str) {
    io.err(s);
    io.err("\n");
}

/// A JS number for a serde Value: integral values print without `.0`.
pub fn js_num(v: f64) -> Value {
    impeccable_context::util::js_num(v)
}

/// JS `Number(x)` over a JSON value: numbers pass, numeric strings parse,
/// null → 0, booleans → 0/1, anything else NaN (`None`).
pub fn js_number(v: Option<&Value>) -> Option<f64> {
    match v {
        None => None,
        Some(Value::Null) => Some(0.0),
        Some(Value::Bool(b)) => Some(if *b { 1.0 } else { 0.0 }),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => {
            let n = impeccable_core::js::string_to_number(s);
            if n.is_nan() {
                None
            } else {
                Some(n)
            }
        }
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// impeccable#65: a file that can be written, but not replaced. For the superuser a read-only folder is none.
    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_replaced_is_written() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = std::env::temp_dir().join(format!("impeccable-write-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("shut")).unwrap();
        let mode = |bits: u32| std::fs::set_permissions(tmp.join("shut"), std::fs::Permissions::from_mode(bits)).unwrap();
        for file in [tmp.join("a".repeat(250)), tmp.join("shut/a.html")] {
            std::fs::write(&file, "before").unwrap();
            mode(0o555);
            write_file_atomic(file.to_str().unwrap(), "after").unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "after");
            mode(0o755);
        }
        // One that is not there is not made in another way.
        assert!(write_file_atomic(tmp.join("b".repeat(250)).to_str().unwrap(), "new").is_err());
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// As with a full disk: no file may grow past a limit, in a process of its own.
    #[cfg(unix)]
    #[test]
    fn a_write_in_place_that_fails_leaves_the_text_from_before() {
        const NAME: &str = "util::tests::a_write_in_place_that_fails_leaves_the_text_from_before";
        if let Ok(file) = std::env::var("IMPECCABLE_TEST_NO_ROOM") {
            assert!(write_file_atomic(&file, &"new ".repeat(50_000)).is_err());
            return;
        }
        let tmp = std::env::temp_dir().join(format!("impeccable-no-room-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let file = tmp.join("a".repeat(250));
        for before in ["old ".repeat(40_000), "old".into()] {
            std::fs::write(&file, &before).unwrap();
            let out = std::process::Command::new("sh")
                .args(["-c", "trap '' 25; ulimit -f 40; exec \"$0\" --exact \"$1\""])
                .args([std::env::current_exe().unwrap().as_os_str(), NAME.as_ref()])
                .env("IMPECCABLE_TEST_NO_ROOM", &file)
                .output()
                .unwrap();
            assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed"), "{out:?}");
            assert!(std::fs::read_to_string(&file).unwrap() == before, "{} bytes before", before.len());
        }
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// impeccable#116: a committed link at a file of the live state is replaced, and one on a folder above it is not followed.
    #[cfg(unix)]
    #[test]
    fn a_state_file_is_not_written_through_a_link() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let tmp = std::env::temp_dir().join(format!("impeccable-state-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("other")).unwrap();
        std::fs::create_dir_all(tmp.join("app/.impeccable/live/manual-edit-evidence")).unwrap();
        let (notes, live) = (tmp.join("other/notes.txt"), tmp.join("app/.impeccable/live"));
        std::fs::write(&notes, "theirs").unwrap();
        let app = tmp.join("app").to_str().unwrap().to_string();
        let env = Env::new();
        let untouched = || {
            assert_eq!(std::fs::read_to_string(&notes).unwrap(), "theirs");
            assert_eq!(std::fs::read_dir(tmp.join("other")).unwrap().count(), 1);
        };
        let own = |file: &std::path::Path| std::fs::symlink_metadata(file).unwrap().is_file();
        let empty = crate::manual_edits::buffer::Buffer { entries: vec![] };
        for target in ["notes.txt", "new.txt"] {
            let files = ["x.json", "pending-manual-edits.json", "manual-edit-evidence/e1.json"].map(|f| live.join(f));
            for file in &files {
                let _ = std::fs::remove_file(file);
                symlink(tmp.join("other").join(target), file).unwrap();
            }
            write_state_file(&app, ".impeccable/live/x.json", "ours").unwrap();
            crate::manual_edits::buffer::write_buffer(&app, &env, &empty).unwrap();
            crate::manual_edits::apply::write_manual_apply_evidence("e1", &serde_json::json!({}), &app, &env);
            untouched();
            assert!(files.iter().all(|f| own(f)), "{target}");
            assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), "ours");
        }
        // One of ours keeps its mode.
        std::fs::set_permissions(live.join("x.json"), std::fs::Permissions::from_mode(0o600)).unwrap();
        write_state_file(&app, ".impeccable/live/x.json", "again").unwrap();
        assert_eq!(std::fs::metadata(live.join("x.json")).unwrap().permissions().mode() & 0o777, 0o600);
        for folder in [".impeccable/live", ".impeccable"] {
            std::fs::remove_dir_all(tmp.join("app").join(folder)).unwrap();
            symlink(tmp.join("other"), tmp.join("app").join(folder)).unwrap();
            assert!(write_state_file(&app, ".impeccable/live/x.json", "ours").is_err(), "{folder}");
            assert!(crate::manual_edits::buffer::write_buffer(&app, &env, &empty).is_err(), "{folder}");
            untouched();
            std::fs::remove_file(tmp.join("app").join(folder)).unwrap();
            std::fs::create_dir_all(&live).unwrap();
        }
        write_state_file(&app, ".impeccable/live/x.json", "ours").unwrap();
        // Nor is an evidence file deleted through one.
        let evidence = serde_json::json!(".impeccable/live/manual-edit-evidence/e9.json");
        let remove = || crate::manual_edits::apply::remove_manual_apply_evidence(Some(&evidence), &app, &env);
        std::fs::write(tmp.join("other/e9.json"), "theirs").unwrap();
        symlink(tmp.join("other"), live.join("manual-edit-evidence")).unwrap();
        assert!(!remove() && tmp.join("other/e9.json").exists());
        std::fs::remove_file(live.join("manual-edit-evidence")).unwrap();
        std::fs::rename(tmp.join("other"), live.join("manual-edit-evidence")).unwrap();
        assert!(remove(), "control");
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    /// deepsec impeccable#44: the server.json the live server writes is owner-only, its directory too,
    /// and a leftover world-readable file is replaced, not rewritten with its old mode.
    #[cfg(unix)]
    #[test]
    fn the_live_server_token_file_is_owner_only_even_over_a_world_readable_one() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let cwd = std::env::temp_dir().join(format!("impeccable-secret-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&cwd);
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd_s = cwd.to_str().unwrap();
        let env = Env::new();
        let first =
            crate::paths::write_live_server_info(cwd_s, &env, &serde_json::json!({"token": "one"}));
        let file = std::path::PathBuf::from(&first);
        let live = file.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&live, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

        let again =
            crate::paths::write_live_server_info(cwd_s, &env, &serde_json::json!({"token": "two"}));

        assert_eq!(again, first);
        assert_eq!(mode(&file), 0o600, "server.json");
        assert_eq!(mode(&live), 0o700, "its directory");
        assert!(std::fs::read_to_string(&file).unwrap().contains("two"));
        std::fs::remove_dir_all(&cwd).unwrap();
    }

    /// A stale temp file of the name this process would use (a killed process whose pid came back) does
    /// not block the write.
    #[cfg(unix)]
    #[test]
    fn a_stale_temp_file_does_not_block_a_secret_write() {
        let dir = std::env::temp_dir().join(format!("impeccable-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("server.json");
        let file_s = file.to_str().unwrap();
        for seq in 0..64 {
            std::fs::write(
                format!("{file_s}.{}-{seq}.tmp", std::process::id()),
                "stale",
            )
            .unwrap();
        }
        write_secret_file(file_s, "fresh").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "fresh");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dates() {
        assert_eq!(
            date_parse_ms("2026-08-01T10:01:00.000Z"),
            Some(1785578460000)
        );
        assert_eq!(
            date_parse_ms("2026-08-01T00:00:00.000Z"),
            Some(1785542400000)
        );
        assert_eq!(date_parse_ms("nope"), None);
    }
    #[test]
    fn b64() {
        assert_eq!(
            base64_encode(b"default-src 'self'"),
            "ZGVmYXVsdC1zcmMgJ3NlbGYn"
        );
        assert_eq!(
            base64_decode("ZGVmYXVsdC1zcmMgJ3NlbGYn"),
            b"default-src 'self'"
        );
    }
}
