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
/// of this user's in the temp directory.
fn places(env: &Env) -> Vec<PathBuf> {
    let home = PathBuf::from(impeccable_context::util::homedir(env)).join(".impeccable");
    #[cfg(unix)]
    let user = unsafe { libc::getuid() }.to_string();
    #[cfg(not(unix))]
    let user = "user".to_string();
    let temp = std::env::temp_dir().join(format!("impeccable-{user}"));
    vec![home.join(FILE), temp.join(FILE)]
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

/// A real file, and one that nobody else can write.
fn our_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| {
        #[cfg(unix)]
        if std::os::unix::fs::MetadataExt::mode(&m) & 0o022 != 0 {
            return false;
        }
        m.file_type().is_file() && is_ours(&m)
    })
}

fn read_key(path: &Path) -> Option<String> {
    if !our_folder(path.parent()?) || !our_file(path) {
        return None;
    }
    let text = std::fs::read_to_string(path).ok()?;
    let key = text.trim_end();
    is_mac(key).then(|| key.to_string())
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
        open.open(&tmp)?.write_all(format!("{key}\n").as_bytes())?;
        // A link, not a rename: it fails when the name is taken, and the file is never there half written.
        std::fs::hard_link(&tmp, path)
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
        let places = places(env);
        let mut keys: Vec<String> = places.iter().filter_map(|p| read_key(p)).collect();
        if keys.is_empty() && create {
            keys.extend(places.iter().find_map(|p| create_key(p)));
        }
        keys.push(OWN.clone());
        keys.retain(|k| !k.is_empty());
        let project = std::fs::canonicalize(project)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| project.to_string());
        Signer { project, keys }
    }

    fn mac(&self, key: &str, kind: &str, id: &str, body: &str) -> String {
        hmac_hex(key.as_bytes(), &["impeccable-live-1", kind, &self.project, id, body])
    }

    pub fn sign(&self, kind: &str, id: &str, body: &str) -> String {
        self.keys.first().map(|k| self.mac(k, kind, id, body)).unwrap_or_default()
    }

    pub fn verify(&self, kind: &str, id: &str, body: &str, mac: &str) -> bool {
        is_mac(mac)
            && self.keys.iter().any(|k| {
                let ours = self.mac(k, kind, id, body);
                ours.bytes().zip(mac.bytes()).fold(0, |d, (a, b)| d | (a ^ b)) == 0
            })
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
        let (open, mac) = line.strip_suffix("\"}")?.rsplit_once(LINE_MAC)?;
        let body = format!("{open}}}");
        self.verify("journal", id, &body, mac).then_some(body)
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
            Env::from([("HOME".to_string(), home.clone()), ("USERPROFILE".to_string(), home)])
        }
        fn key(&self) -> PathBuf {
            self.0.join(".impeccable").join(FILE)
        }
    }

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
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
            // The other home's key is not this one's, so the temp directory's cannot be what matched.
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
        std::fs::set_permissions(home.key(), std::fs::Permissions::from_mode(0o622)).unwrap();
        assert_eq!(read_key(&home.key()), None);
        std::fs::set_permissions(home.key(), std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(read_key(&home.key()), Some(key));
        let kept = home.0.join("kept");
        std::fs::rename(home.key(), &kept).unwrap();
        std::os::unix::fs::symlink(&kept, home.key()).unwrap();
        assert_eq!(read_key(&home.key()), None);
    }
}
