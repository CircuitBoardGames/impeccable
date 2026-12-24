//! impeccable#95: which session journals this machine wrote. A checkout can commit a journal under
//! `.impeccable/live/sessions/`, and the free text in it (a `steer`, a prompt, a comment) reaches the agent as an order.
//! No check of the text can tell it from the user's own. So every line the store writes carries a MAC made with a key
//! that is kept outside the project, and a line without a valid one is not read.
//!
//! The MAC covers the project's path and the session id, so a line is good only where it was written. A project that was
//! moved, a journal from another machine and one from a version before this have no pending events.

use crate::util::Env;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const FILE: &str = "live-journal.key";
const LINE_MAC: &str = ",\"mac\":\"";
const HEX_LEN: usize = 64;

/// HMAC-SHA256 (RFC 2104), in hex.
fn hmac_hex(key: &[u8], parts: &[&str]) -> String {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            inner.update(b"\n");
        }
        inner.update(part.as_bytes());
    }
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn is_mac(s: &str) -> bool {
    s.len() == HEX_LEN && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Where the key may be: the user's own `~/.impeccable`, or, for an agent in a sandbox that cannot write there, a folder
/// of this user's in the temp directory. Neither if it is in the checkout, which would then bring the key to its own lines:
/// `HOME` can be empty, the project itself or a folder beside it, and `TMPDIR` a folder of the repository. An archive
/// unpacked in the temp directory can bring that folder too, so there the key must have the time it was made, see `number`.
fn places(env: &Env, project: &Path) -> Vec<PathBuf> {
    let user_home = PathBuf::from(impeccable_context::util::homedir(env));
    let home = user_home.join(".impeccable");
    #[cfg(unix)]
    let user = unsafe { libc::getuid() }.to_string();
    #[cfg(not(unix))]
    let user = "user".to_string();
    let temp = env.get("TMPDIR").filter(|t| cfg!(unix) && !t.is_empty()).map_or_else(std::env::temp_dir, PathBuf::from);
    let temp = temp.join(format!("impeccable-{user}"));
    // The outer one is of the project too: a submodule is a folder of the checkout around it.
    let repos: Vec<&Path> = project.ancestors().filter(|d| d.join(".git").exists()).collect();
    let (repo, outer) = (*repos.first().unwrap_or(&project), *repos.last().unwrap_or(&project));
    // A home folder can be a repository of the user's own, with the project in it. What tells it from a checkout is the
    // number in the key file, see `key_in`; where files have none, it is refused.
    let is_repo = cfg!(unix) && std::fs::canonicalize(&user_home).is_ok_and(|h| h == repo);
    let mut places = Vec::new();
    if outside(&home, project) && (is_repo || outside(&home, repo)) {
        places.push(home.join(FILE));
    }
    // The temp directory is shared: another user can have put a link there, to a folder of this user's. Only where files have
    // a number: on Windows an archive unpacked there would bring a key that counts.
    let timed = cfg!(unix) && temp.ancestors().find(|d| d.exists()).is_some_and(|d| born(d).is_some());
    if timed && outside(&temp, outer) && !std::fs::symlink_metadata(&temp).is_ok_and(|m| m.file_type().is_symlink()) {
        places.push(temp.join(FILE));
    }
    places
}

/// Whether `dir`, its links followed as far as it exists, is not in `project`.
fn outside(dir: &Path, project: &Path) -> bool {
    let real = dir.ancestors().find_map(|d| std::fs::canonicalize(d).ok());
    dir.is_absolute() && real.is_some_and(|real| !real.starts_with(project))
}

/// Whether `m` belongs to this user: the temp directory is shared, and another user may have been there first.
#[cfg(unix)]
fn is_ours(m: &std::fs::Metadata) -> bool {
    std::os::unix::fs::MetadataExt::uid(m) == unsafe { libc::getuid() }
}
#[cfg(not(unix))]
fn is_ours(_: &std::fs::Metadata) -> bool {
    true
}

fn our_folder(dir: &Path) -> bool {
    std::fs::metadata(dir).is_ok_and(|m| m.is_dir() && is_ours(&m))
}

/// A real file, and one that nobody else can read or write: git writes 0644, so a committed key is none.
fn our_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::mode(&m) & 0o077 != 0 {
            return false;
        }
        m.file_type().is_file() && is_ours(&m)
    })
}

/// When the file at `path` was made, in nanoseconds. None where the file system does not keep it. Nothing can set it on
/// Linux. On macOS an older modification time, which `tar` sets, moves it back: there the inode is what is not known before.
#[cfg(target_os = "linux")]
fn born(path: &Path) -> Option<i128> {
    // Not `Metadata::created`: with musl, which the Linux binaries are built for, that is always an error.
    let path = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(path.as_os_str())).ok()?;
    const STATX_BTIME: libc::c_uint = 0x800;
    let mut statx = [0u8; 256];
    let done = unsafe {
        libc::syscall(libc::SYS_statx, libc::AT_FDCWD, path.as_ptr(), libc::AT_SYMLINK_NOFOLLOW, STATX_BTIME, statx.as_mut_ptr())
    };
    // `stx_mask` is first, and `stx_btime` at byte 80: seconds, then nanoseconds.
    let word = |at: usize| u32::from_ne_bytes([statx[at], statx[at + 1], statx[at + 2], statx[at + 3]]);
    let seconds = i64::from_ne_bytes(statx[80..88].try_into().ok()?);
    let time = i128::from(seconds) * 1_000_000_000 + i128::from(word(88));
    (done == 0 && word(0) & STATX_BTIME != 0 && time > 0).then_some(time)
}
#[cfg(not(target_os = "linux"))]
fn born(path: &Path) -> Option<i128> {
    let made = std::fs::symlink_metadata(path).ok()?.created().ok()?;
    i128::try_from(made.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos()).ok()
}

/// What only this file has: `<inode>.<when it was made>`, or `<inode>` alone. A link and a rename keep it, and a copy has
/// another one. The inode alone can be known before: on a new tmpfs they count from 1.
#[cfg(unix)]
pub(crate) fn number(path: &Path) -> Option<String> {
    let inode = std::os::unix::fs::MetadataExt::ino(&std::fs::symlink_metadata(path).ok()?);
    Some(born(path).map_or_else(|| inode.to_string(), |time| format!("{inode}.{time}")))
}
#[cfg(not(unix))]
pub(crate) fn number(_: &Path) -> Option<String> {
    Some("0".to_string())
}

/// Whether the file at `path` is the one that was given the number `of`. Never where files have none, or where the time it was
/// made is not told: the inode alone can be known before.
pub(crate) fn is_the_file(path: &Path, of: &str) -> bool {
    cfg!(unix) && of.contains('.') && number(path).is_some_and(|is| of == is)
}

/// Whether a key file that names the number `of` is the one that has the number `is`. A process that is not told the time (an
/// old seccomp profile) goes by the inode: it would replace the good key of the others, and they would replace its own.
fn same_file(of: &str, is: &str) -> bool {
    of == is || (!is.contains('.') && of.split_once('.').is_some_and(|(inode, _)| inode == is))
}

/// The key in `text`, the content of the file at `path`: `<key> <the file's number>`. A checkout or an unpacked archive can
/// bring a key file, with its mode too, but not know the number it gets.
fn key_in(text: &str, path: &Path) -> Option<String> {
    let (key, of) = text.trim_end().split_once(' ')?;
    (is_mac(key) && number(path).is_some_and(|is| same_file(of, &is))).then(|| key.to_string())
}

fn read_key(path: &Path) -> Option<String> {
    if !our_folder(path.parent()?) || !our_file(path) {
        return None;
    }
    key_in(&std::fs::read_to_string(path).ok()?, path)
}

/// Whether something is at `path` that can never be a key: an empty file after a power cut, a link, a file others can
/// read, a copy. One that only cannot be read now may be good, and is left alone.
fn spoiled(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
        && (!our_file(path) || std::fs::read(path).is_ok_and(|b| key_in(&String::from_utf8_lossy(&b), path).is_none()))
}

/// `dir`, locked, or None if another process holds it for a second: a stopped one would hold this one for ever.
fn lock_folder(dir: &Path) -> Option<std::fs::File> {
    let folder = std::fs::File::open(dir).ok()?;
    let free = |i| {
        if i > 0 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        !matches!(folder.try_lock(), Err(std::fs::TryLockError::WouldBlock))
    };
    (0..50).any(free).then_some(folder)
}

/// Puts a new key at `path`, unless one is there: of two processes that both start without one, both use the first.
fn create_key(path: &Path) -> Option<String> {
    let dir = path.parent()?;
    if !dir.exists() {
        let mut make = std::fs::DirBuilder::new();
        make.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
        make.create(dir).ok()?;
    }
    if !our_folder(dir) {
        return None;
    }
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).ok()?;
    let key: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let tmp = dir.join(format!("{FILE}.{}", crate::random::random_uuid()));
    let written = (|| {
        use std::io::Write;
        let mut open = std::fs::OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        let mut file = open.open(&tmp)?;
        file.write_all(format!("{key} {}\n", number(&tmp).unwrap_or_default()).as_bytes())?;
        file.sync_all()?;
        // One process at a time, or the rename below puts this key over a good one that another has just made. Where a folder
        // cannot be locked, or not within a second, that can still happen.
        let _held = lock_folder(dir);
        // A link, not a rename: it fails when the name is taken, and the file is never there half written. Not every
        // filesystem has links.
        if spoiled(path) {
            return std::fs::rename(&tmp, path);
        }
        std::fs::hard_link(&tmp, path).or_else(|e| match std::fs::symlink_metadata(path) {
            Err(_) => std::fs::rename(&tmp, path),
            Ok(_) => Err(e),
        })
    })();
    let _ = std::fs::remove_file(&tmp);
    let _ = written;
    read_key(path)
}

/// The key of a process that can keep none: it still reads what it wrote itself, and nothing is restored after it ends.
static OWN: once_cell::sync::Lazy<String> = once_cell::sync::Lazy::new(|| {
    let mut bytes = [0u8; 32];
    match getrandom::getrandom(&mut bytes) {
        Ok(()) => bytes.iter().map(|b| format!("{b:02x}")).collect(),
        // Without randomness there is no key that others do not know; nothing verifies against an empty one.
        Err(_) => String::new(),
    }
});

/// Signs and checks what the session store of one project keeps.
pub struct Signer {
    project: String,
    keys: Vec<String>,
}

impl Signer {
    /// `create` makes a key if there is none: for a writer. A reader only looks for one.
    pub fn new(project: &str, env: &Env, create: bool) -> Signer {
        let project = std::fs::canonicalize(project).unwrap_or_else(|_| PathBuf::from(project));
        let mut keys: Vec<String> = Vec::new();
        // The home folder first, even when the temp directory has a key: that one is gone after a restart.
        for place in places(env, &project) {
            let key = read_key(&place).or_else(|| if create && keys.is_empty() { create_key(&place) } else { None });
            keys.extend(key);
        }
        keys.push(OWN.clone());
        keys.retain(|k| !k.is_empty());
        Signer { project: project.to_string_lossy().into_owned(), keys }
    }

    /// Reads with `seen` too, the keys this process has read before, and adds its own to them: a key file that is replaced
    /// while the server runs takes no session from it.
    pub fn remembering(mut self, seen: &mut Vec<String>) -> Signer {
        seen.extend(self.keys.iter().filter(|k| !seen.contains(k)).cloned().collect::<Vec<_>>());
        self.keys.extend(seen.iter().filter(|k| !self.keys.contains(k)).cloned().collect::<Vec<_>>());
        self
    }

    fn mac(&self, key: &str, kind: &str, id: &str, body: &str) -> String {
        hmac_hex(key.as_bytes(), &["impeccable-live-1", kind, &self.project, id, body])
    }

    /// Whether there is only the key of this process, so that nothing it writes is read after it.
    pub fn keeps_nothing(&self) -> bool {
        self.keys.iter().all(|k| *k == *OWN)
    }

    /// The same, but signing with `key`. What goes on is signed like what is there, or one who has only the key it began with
    /// (a sandbox) reads the beginning and not the end: the session is open there after it was closed here.
    pub fn with(mut self, key: &str) -> Signer {
        if let Some(i) = self.keys.iter().position(|k| k == key) {
            self.keys[..=i].rotate_right(1);
        }
        self
    }

    pub fn sign(&self, kind: &str, id: &str, body: &str) -> String {
        self.keys.first().map(|k| self.mac(k, kind, id, body)).unwrap_or_default()
    }

    /// The key that made `mac`, if it is one of this machine's.
    pub fn verify(&self, kind: &str, id: &str, body: &str, mac: &str) -> Option<&str> {
        let made = |k: &&String| {
            let ours = self.mac(k, kind, id, body);
            ours.bytes().zip(mac.bytes()).fold(0, |d, (a, b)| d | (a ^ b)) == 0
        };
        self.keys.iter().filter(|_| is_mac(mac)).find(made).map(String::as_str)
    }

    /// `line`, a JSON object, with its MAC as the last member.
    pub fn sign_line(&self, id: &str, line: &str) -> String {
        match line.strip_suffix('}') {
            Some(open) => format!("{open}{LINE_MAC}{}\"}}", self.sign("journal", id, line)),
            None => line.to_string(),
        }
    }

    /// The line as it was signed, or None if this machine did not write it for this project and session.
    pub fn checked_line(&self, id: &str, line: &str) -> Option<String> {
        self.line_and_key(id, line).map(|(body, _)| body)
    }

    pub fn line_and_key(&self, id: &str, line: &str) -> Option<(String, &str)> {
        let (open, mac) = line.strip_suffix("\"}")?.rsplit_once(LINE_MAC)?;
        let body = format!("{open}}}");
        let key = self.verify("journal", id, &body, mac)?;
        Some((body, key))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_is_rfc_4231s() {
        // Test cases 1, 2 and 6 (a key longer than a block).
        let cases: [(&[u8], &str, &str); 3] = [
            (&[0x0b; 20], "Hi There", "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"),
            (b"Jefe", "what do ya want for nothing?", "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"),
            (
                &[0xaa; 131],
                "Test Using Larger Than Block-Size Key - Hash Key First",
                "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54",
            ),
        ];
        for (key, text, mac) in cases {
            assert_eq!(hmac_hex(key, &[text]), mac);
        }
    }

    struct Home(PathBuf);

    impl Home {
        fn new(name: &str) -> Home {
            let dir = std::env::temp_dir().join(format!("impeccable-key-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Home(dir)
        }
        fn env(&self) -> Env {
            let home = self.0.to_string_lossy().into_owned();
            let temp = self.0.join("tmp").to_string_lossy().into_owned();
            Env::from([("HOME".to_string(), home.clone()), ("USERPROFILE".to_string(), home), ("TMPDIR".to_string(), temp)])
        }
        fn key(&self) -> PathBuf {
            self.0.join(".impeccable").join(FILE)
        }
        #[cfg(unix)]
        fn temp_key(&self) -> PathBuf {
            self.0.join(format!("tmp/impeccable-{}", unsafe { libc::getuid() })).join(FILE)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_file_is_known_by_its_inode_and_the_time_it_was_made() {
        let home = Home::new("the-file");
        let [file, other] = ["a", "b"].map(|name| home.0.join(name));
        std::fs::write(&file, "x").unwrap();
        std::fs::write(&other, "x").unwrap();
        let of = number(&file).unwrap();
        // Where the file system does not tell the time, no number is good.
        assert_eq!(is_the_file(&file, &of), cfg!(unix) && of.contains('.'));
        assert!(!is_the_file(&other, &of), "another file");
        for guess in [of.split('.').next().unwrap(), "", ".", "0"] {
            assert!(!is_the_file(&file, guess), "{guess:?}");
        }
        std::fs::rename(&file, home.0.join("c")).unwrap();
        assert_eq!(is_the_file(&home.0.join("c"), &of), cfg!(unix) && of.contains('.'), "renamed");
    }

    #[test]
    fn a_line_is_good_only_as_it_was_written() {
        let (home, other) = (Home::new("line"), Home::new("line-other"));
        let ours = Signer::new("/project", &home.env(), true);
        const LINE: &str = r#"{"seq":1,"event":{"message":"a \"mac\":\"b\"}"}}"#;
        let signed = ours.sign_line("web", LINE);
        assert_eq!(ours.checked_line("web", &signed).as_deref(), Some(LINE));
        assert!(serde_json::from_str::<serde_json::Value>(&signed).unwrap()["mac"].is_string());
        // A later process reads it.
        assert!(Signer::new("/project", &home.env(), false).checked_line("web", &signed).is_some());

        let theirs = Signer::new("/project", &other.env(), true);
        let elsewhere = Signer::new("/project2", &home.env(), true);
        for (what, signer, id, line) in [
            ("no mac", &ours, "web", LINE.to_string()),
            ("another text", &ours, "web", signed.replace("\"seq\":1", "\"seq\":2")),
            ("another session", &ours, "web2", signed.clone()),
            ("another project", &elsewhere, "web", signed.clone()),
            ("another key", &ours, "web", theirs.sign_line("web", LINE)),
            ("an empty mac", &ours, "web", format!("{}{LINE_MAC}\"}}", &LINE[..LINE.len() - 1])),
            ("text after it", &ours, "web", format!("{signed} ")),
        ] {
            assert_eq!(signer.checked_line(id, &line), None, "{what}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_key_is_the_users_alone_and_stays() {
        use std::os::unix::fs::PermissionsExt;
        let home = Home::new("mode");
        assert_eq!(read_key(&home.key()), None);
        let key = create_key(&home.key()).unwrap();
        assert_eq!(std::fs::metadata(home.key()).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(create_key(&home.key()), Some(key.clone()), "a second process takes the first one's");
        assert_eq!(std::fs::read_dir(home.key().parent().unwrap()).unwrap().count(), 1, "no temp file stays");

        // One that another user could have written is not a key: by its mode, or as a link.
        for mode in [0o622, 0o644, 0o640] {
            std::fs::set_permissions(home.key(), std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(read_key(&home.key()), None, "{mode:o}");
        }
        std::fs::set_permissions(home.key(), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_key(&home.key()), Some(key));
        let kept = home.0.join("kept");
        std::fs::rename(home.key(), &kept).unwrap();
        std::os::unix::fs::symlink(&kept, home.key()).unwrap();
        assert_eq!(read_key(&home.key()), None);
    }

    /// A key is made again where it is spoiled, and in the home folder even when the temp directory has one.
    #[cfg(unix)]
    #[test]
    fn the_home_key_is_made_and_mended() {
        use std::os::unix::fs::PermissionsExt;
        let home = Home::new("mend");
        let env = home.env();
        let sign = |create| Signer::new("/project", &env, create);
        // The home folder cannot hold one: a file is in the way.
        std::fs::write(home.0.join(".impeccable"), "").unwrap();
        let early = sign(true).sign_line("web", "{}");
        assert!(home.temp_key().is_file() && sign(false).checked_line("web", &early).is_some());
        std::fs::remove_file(home.0.join(".impeccable")).unwrap();
        let late = sign(true).sign_line("web", "{}");
        assert!(sign(false).checked_line("web", &early).is_some(), "what the temp key signed is still read");
        std::fs::remove_file(home.temp_key()).unwrap();
        assert!(sign(false).checked_line("web", &late).is_some(), "a restart empties the temp directory");

        let kept = home.0.join("kept");
        let spoil: [(&str, &dyn Fn()); 4] = [
            ("empty", &|| std::fs::write(home.key(), "").unwrap()),
            ("not text", &|| std::fs::write(home.key(), [0xff; 65]).unwrap()),
            ("others can write it", &|| std::fs::set_permissions(home.key(), std::fs::Permissions::from_mode(0o666)).unwrap()),
            ("a link", &|| {
                std::fs::rename(home.key(), &kept).unwrap();
                std::os::unix::fs::symlink(&kept, home.key()).unwrap();
            }),
        ];
        for (what, spoil) in spoil {
            spoil();
            assert_eq!(read_key(&home.key()), None, "{what}");
            let line = sign(true).sign_line("web", "{}");
            assert!(read_key(&home.key()).is_some(), "{what}");
            assert!(sign(false).checked_line("web", &line).is_some(), "{what}");
        }
        assert!(kept.is_file(), "the link was replaced, not what it led to");
    }

    /// A process that is not told when a file was made keeps the key of one that is. The other way round the time is missing.
    #[test]
    fn without_the_time_the_inode_decides() {
        for (of, is, same) in [
            ("7.5", "7.5", true),
            ("7", "7", true),
            ("7.5", "7", true),
            ("7.5", "7.6", false),
            ("7", "7.5", false),
            ("7.", "7.5", false),
            ("8.5", "7", false),
            ("77.5", "7", false),
            ("", "7", false),
        ] {
            assert_eq!(same_file(of, is), same, "{of} for {is}");
        }
    }

    /// A stopped process that holds the folder does not hold every other one.
    #[cfg(unix)]
    #[test]
    fn a_held_folder_is_waited_for_a_second() {
        let home = Home::new("held");
        let dir = home.key().parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&dir).unwrap();
        let held = std::fs::File::open(&dir).unwrap();
        held.lock().unwrap();
        assert!(lock_folder(&dir).is_none());
        assert!(create_key(&home.key()).is_some());
        drop(held);
        assert!(lock_folder(&dir).is_some(), "control");
    }

    /// Many starts at once, all of them with a key file that is none.
    #[cfg(unix)]
    #[test]
    fn a_spoiled_key_is_mended_once() {
        let home = Home::new("race");
        std::fs::create_dir_all(home.key().parent().unwrap()).unwrap();
        // Without the lock, 40 rounds pass now and then.
        for round in 0..120 {
            std::fs::write(home.key(), "").unwrap();
            let start = std::sync::Barrier::new(16);
            let made: Vec<_> = std::thread::scope(|s| {
                let one = || {
                    start.wait();
                    create_key(&home.key())
                };
                let all: Vec<_> = (0..16).map(|_| s.spawn(one)).collect();
                all.into_iter().map(|t| t.join().unwrap()).collect()
            });
            let kept = read_key(&home.key());
            assert!(kept.is_some() && made.iter().all(|k| *k == kept), "round {round}");
        }
    }

    /// A checkout can commit a key, and lines signed with it.
    #[cfg(unix)]
    #[test]
    fn a_key_in_the_checkout_is_none() {
        let home = Home::new("inside");
        let repo = std::fs::canonicalize(&home.0).unwrap().join("repo");
        let app = repo.join("app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&app).unwrap();
        let user = format!("impeccable-{}", unsafe { libc::getuid() });
        let key = "ab".repeat(32);
        // Another project this user cloned: outside this checkout, and its files are this user's.
        let clone = home.0.join("clone");
        let outer = std::fs::canonicalize(&home.0).unwrap().join("outer");
        let module = outer.join("module");
        std::fs::create_dir_all(module.join(".git")).unwrap();
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        // With the mode and the number of a key: these rows are about the place.
        let put_key = |dir: &Path, mode| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join(FILE), "").unwrap();
            let own = number(&dir.join(FILE)).unwrap();
            std::fs::write(dir.join(FILE), format!("{key} {own}\n")).unwrap();
            std::fs::set_permissions(dir.join(FILE), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        for dir in [app.join(".impeccable"), app.join("tmp").join(&user), repo.join("tmp").join(&user), clone.clone()] {
            put_key(&dir, 0o600);
        }
        put_key(&repo.join(".home/.impeccable"), 0o600);
        put_key(&outer.join("tmp").join(&user), 0o600);
        std::os::unix::fs::symlink(&app, home.0.join("alias")).unwrap();
        std::fs::create_dir(home.0.join("tmp")).unwrap();
        std::os::unix::fs::symlink(app.join("tmp").join(&user), home.temp_key().parent().unwrap()).unwrap();
        std::fs::create_dir(home.0.join("tmp2")).unwrap();
        std::os::unix::fs::symlink(&clone, home.0.join("tmp2").join(&user)).unwrap();
        let text = |p: &Path| p.to_str().unwrap().to_string();
        let good = home.env();
        let project = text(&app);
        let signed = |project: &str| Signer { project: project.to_string(), keys: vec![key.clone()] }.sign_line("web", "{}");
        let theirs = signed(&project);
        for (what, home_dir, temp) in [
            ("home is the project", project.clone(), good["TMPDIR"].clone()),
            ("home is a link to it", text(&home.0.join("alias")), good["TMPDIR"].clone()),
            ("home is a folder beside it", text(&repo.join(".home")), good["TMPDIR"].clone()),
            ("temp in the project", good["HOME"].clone(), text(&app.join("tmp"))),
            ("temp in the repository", good["HOME"].clone(), text(&repo.join("tmp"))),
            ("the temp folder is a link into it", good["HOME"].clone(), good["TMPDIR"].clone()),
            ("the temp folder is a link to another project", good["HOME"].clone(), text(&home.0.join("tmp2"))),
            ("relative", ".".to_string(), "tmp".to_string()),
        ] {
            let env = Env::from([("HOME".to_string(), home_dir), ("TMPDIR".to_string(), temp)]);
            for create in [false, true] {
                assert_eq!(Signer::new(&project, &env, create).checked_line("web", &theirs), None, "{what}");
            }
        }
        let env = Env::from([("HOME".to_string(), good["HOME"].clone()), ("TMPDIR".to_string(), text(&outer.join("tmp")))]);
        let module = text(&module);
        assert_eq!(Signer::new(&module, &env, false).checked_line("web", &signed(&module)), None, "temp around a submodule");
        // A home folder that is the repository: the key is the user's own with the mode it was made with, and not with git's.
        let env = Env::from([("HOME".to_string(), text(&repo)), ("TMPDIR".to_string(), good["TMPDIR"].clone())]);
        for (mode, ours) in [(0o600, true), (0o644, false)] {
            put_key(&repo.join(".impeccable"), mode);
            assert_eq!(Signer::new(&project, &env, false).checked_line("web", &theirs).is_some(), ours, "{mode:o}");
        }
        // Unpacked by `tar`, it has the mode, and the number of another file.
        put_key(&repo.join(".impeccable"), 0o600);
        let at = repo.join(".impeccable").join(FILE);
        std::fs::copy(&at, repo.join("copy")).unwrap();
        std::fs::rename(repo.join("copy"), &at).unwrap();
        assert!(our_file(&at) && spoiled(&at));
        for create in [false, true] {
            assert_eq!(Signer::new(&project, &env, create).checked_line("web", &theirs), None, "a copy");
        }
        // The temp directory that the project is in too: an archive unpacked there brings both.
        let shared = std::fs::canonicalize(&home.0).unwrap().join("shared");
        let beside = shared.join("app");
        std::fs::create_dir_all(beside.join(".git")).unwrap();
        put_key(&shared.join(&user), 0o600);
        let env = Env::from([("HOME".to_string(), good["HOME"].clone()), ("TMPDIR".to_string(), text(&shared))]);
        let beside = text(&beside);
        let counts = || Signer::new(&beside, &env, false).checked_line("web", &signed(&beside)).is_some();
        let at = shared.join(&user).join(FILE);
        let own = number(&at).unwrap();
        let (inode, _) = own.split_once('.').expect("this file system keeps when a file was made");
        assert!(counts(), "control");
        // Its author can know the inode, and not when it is unpacked.
        for guess in [inode.to_string(), format!("{inode}."), format!("{inode}.1")] {
            std::fs::write(&at, format!("{key} {guess}\n")).unwrap();
            assert!(!counts(), "{guess}");
        }
        // The control: the same key, where the user keeps it.
        put_key(home.key().parent().unwrap(), 0o600);
        assert!(Signer::new(&project, &good, false).checked_line("web", &theirs).is_some());
    }
}
