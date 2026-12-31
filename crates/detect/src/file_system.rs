//! Port of `cli/engine/node/file-system.mjs`: the directory walker, the
//! import graph, framework dev-server config detection, and the port probe.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use impeccable_common::scan_path::{found_path_stays_inside, walked_link_stays_inside};
use once_cell::sync::Lazy;
use regex::Regex;

use crate::config::{match_configured_extension, ExtensionEntry};
use crate::jsp;
use crate::util::{re, read_text, ANY, D, WS};

/// JS `SKIP_DIRS`.
pub const SKIP_DIRS: &[&str] = &["node_modules", "dist", "build", "__pycache__"];
/// JS `HIDDEN_SOURCE_DIRS`.
pub const HIDDEN_SOURCE_DIRS: &[&str] = &[".vitepress", ".vuepress", ".storybook"];
/// JS `SCANNABLE_EXTENSIONS` (insertion order matters for `resolveImport`).
pub const SCANNABLE_EXTENSIONS: &[&str] = &[
    ".html",
    ".htm",
    ".css",
    ".scss",
    ".sass",
    ".less",
    ".jsx",
    ".tsx",
    ".js",
    ".ts",
    ".mjs",
    ".cjs",
    ".vue",
    ".svelte",
    ".astro",
    ".blade.php",
];
/// JS `HTML_EXTENSIONS`.
pub const HTML_EXTENSIONS: &[&str] = &[".html", ".htm"];

/// JS: file-system.mjs#hasScannableExtension
pub fn has_scannable_extension(filename: &str) -> bool {
    has_scannable_extension_with(filename, &[])
}

/// Built-in scannable extensions plus configured suffix matches (#822).
pub fn has_scannable_extension_with(filename: &str, extra_exts: &[ExtensionEntry]) -> bool {
    let lower = impeccable_core::js::to_lower_case(filename);
    if SCANNABLE_EXTENSIONS.contains(&jsp::extname(&lower).as_str()) {
        return true;
    }
    for ext in SCANNABLE_EXTENSIONS {
        if ext[1..].contains('.') && lower.ends_with(ext) {
            return true;
        }
    }
    match_configured_extension(filename, extra_exts).is_some()
}

// JS: GENERATED_PATH (case-insensitive). Build output, declaration files,
// minified bundles, lockfiles and Impeccable's own throwaway files under
// .impeccable/ (comps, snapshots): the hook and `detect --changed` skip them.
re!(
    GENERATED_PATH_RE,
    r"(?i)(?:\.generated\.[a-z]+$|\.d\.ts$|\.min\.[a-z]+$|[/\\]node_modules[/\\]|[/\\]generated[/\\]|[/\\](?:dist|build|out|\.next|\.cache|coverage|\.impeccable)[/\\]|[/\\]?[^/\\]+\.lock(?:\.json)?$)"
);

pub fn is_generated_path(p: &str) -> bool {
    GENERATED_PATH_RE.is_match(p)
}

/// `HTML_EXTENSIONS.has(path.extname(filePath).toLowerCase())`.
pub fn is_html_path(file_path: &str) -> bool {
    HTML_EXTENSIONS.contains(&impeccable_core::js::to_lower_case(&jsp::extname(file_path)).as_str())
}

/// Engine routing shared by `detect` and the hook: a configured
/// `detector.extensions` entry picks its engine, else `.html`/`.htm` (#795).
pub fn uses_html_engine(file_path: &str, extensions: &[ExtensionEntry]) -> bool {
    match match_configured_extension(file_path, extensions) {
        Some(c) => c.engine == "html",
        None => is_html_path(file_path),
    }
}

/// JS: file-system.mjs#walkDir. Files in `readdirSync` order (the OS order,
/// which Node does not sort either), recursive; an unreadable dir yields [].
pub fn walk_dir(dir: &str) -> Vec<String> {
    walk_dir_reporting(dir, &[], None, &mut |_, _| {})
}

/// JS: file-system.mjs#walkDir(dir, onReadError). An unreadable directory is
/// reported and skipped rather than silently yielding nothing (#711).
pub fn walk_dir_reporting(
    dir: &str,
    extra_exts: &[ExtensionEntry],
    home: Option<&std::path::Path>,
    on_read_error: &mut dyn FnMut(&str, &std::io::Error),
) -> Vec<String> {
    let root = std::fs::canonicalize(dir).ok();
    walk_dir_within(dir, extra_exts, root.as_deref(), home, &mut |_| None, on_read_error)
}

/// Like [`walk_dir_reporting`], but when a subdirectory holds its own
/// `.impeccable` or `.git` boundary, calls `resolve_dir_exts` so custom
/// `detector.extensions` declared in nested projects are honored during the walk.
pub fn walk_dir_reporting_with_exts(
    dir: &str,
    extra_exts: &[ExtensionEntry],
    home: Option<&std::path::Path>,
    resolve_dir_exts: &mut dyn FnMut(&str) -> Option<Vec<ExtensionEntry>>,
    on_read_error: &mut dyn FnMut(&str, &std::io::Error),
) -> Vec<String> {
    let root = std::fs::canonicalize(dir).ok();
    walk_dir_within(dir, extra_exts, root.as_deref(), home, resolve_dir_exts, on_read_error)
}

/// What a directory entry is, by its own type (a symlink is not followed).
#[derive(Clone, Copy, PartialEq)]
enum EntryKind {
    Dir,
    File,
    Symlink,
    /// A FIFO, socket or device: never a candidate, since reading one can block forever or never end.
    Other,
}

/// `walk_dir_reporting` below `root`, the canonical scan root every candidate must resolve inside (impeccable#31).
///
/// JS-PARITY: Node treats every non-directory entry with a scannable name as a candidate, and its read follows a
/// symlink anywhere, so a checked-out `styles.css -> /etc/passwd` or `x.css -> ~/.config/forge/token` was read and its
/// matching lines echoed as finding snippets. Here a symlink is a candidate only if it resolves to a regular file
/// inside the scan root (in-repo symlinks keep working), and a FIFO, socket or device is never one. A symlinked
/// directory is skipped as before.
fn walk_dir_within(
    dir: &str,
    extra_exts: &[ExtensionEntry],
    root: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
    resolve_dir_exts: &mut dyn FnMut(&str) -> Option<Vec<ExtensionEntry>>,
    on_read_error: &mut dyn FnMut(&str, &std::io::Error),
) -> Vec<String> {
    let mut files = Vec::new();
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) => {
            on_read_error(dir, &e);
            return files;
        }
    };
    let mut entries: Vec<(String, EntryKind)> = Vec::new();
    let mut has_boundary = false;
    for entry in rd.flatten() {
        // A name that is not UTF-8 is skipped: its lossy form names a different path, which can be a symlink planted
        // beside it (`a\xff.css` next to `a\u{FFFD}.css -> /etc/passwd`), and the scan would read that instead.
        // JS-PARITY: Node decodes such names lossily too.
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name == ".impeccable" || name == ".git" {
            has_boundary = true;
        }
        let kind = match entry.file_type() {
            Ok(t) if t.is_dir() => EntryKind::Dir,
            Ok(t) if t.is_file() => EntryKind::File,
            Ok(t) if t.is_symlink() => EntryKind::Symlink,
            _ => EntryKind::Other,
        };
        entries.push((name, kind));
    }
    let resolved_exts = if has_boundary {
        resolve_dir_exts(dir)
    } else {
        None
    };
    let active_exts = resolved_exts.as_deref().unwrap_or(extra_exts);
    // Node's readdir returns entries in the order libuv's scandir yields,
    // which on macOS/Linux is sorted by name for the common filesystems.
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    for (name, kind) in entries {
        if SKIP_DIRS.contains(&name.as_str()) {
            continue;
        }
        let is_dir = kind == EntryKind::Dir;
        if is_dir && name.starts_with('.') && !HIDDEN_SOURCE_DIRS.contains(&name.as_str()) {
            continue;
        }
        let full = jsp::join(&[dir, &name]);
        match kind {
            EntryKind::Dir => files.extend(walk_dir_within(&full, active_exts, root, home, resolve_dir_exts, on_read_error)),
            EntryKind::File if has_scannable_extension_with(&name, active_exts) => files.push(full),
            EntryKind::Symlink
                if has_scannable_extension_with(&name, active_exts) && symlink_stays_inside(&full, active_exts, root, home) =>
            {
                files.push(full)
            }
            _ => {}
        }
    }
    files
}

/// Whether what the link at `path` leads to is scanned by its own name too, where `path` is by its. `app.css -> .env`
/// stays in the project, and its name would have the scan read what no scan reads. The other names of a script, a style
/// or a page are fine (`index.js -> index.cjs`). `extra_exts` are those that the project's config adds.
pub fn is_a_link_to_another_kind(path: &std::path::Path, extra_exts: &[ExtensionEntry]) -> bool {
    const SAME_KIND: [&str; 9] =
        ["mjs", "cjs", "mts", "cts", "pcss", "postcss", "styl", "stylus", "xhtml"];
    let scannable =
        |p: &std::path::Path| p.file_name().is_some_and(|n| has_scannable_extension_with(&n.to_string_lossy(), extra_exts));
    let same_kind = |p: &std::path::Path| {
        p.extension().is_some_and(|ext| SAME_KIND.iter().any(|s| ext.eq_ignore_ascii_case(s)))
    };
    scannable(path)
        && std::fs::canonicalize(path)
            .is_ok_and(|real| real.is_file() && !scannable(&real) && !same_kind(&real))
}

/// Whether the symlink at `path` resolves to a regular file inside `root`, inside the project it lies in, and of a
/// kind that is scanned. No root (it could not be canonicalized) admits no symlink.
fn symlink_stays_inside(
    path: &str,
    extra_exts: &[ExtensionEntry],
    root: Option<&std::path::Path>,
    home: Option<&std::path::Path>,
) -> bool {
    let path = std::path::Path::new(path);
    root.is_some_and(|root| walked_link_stays_inside(root, path, home))
        && path.is_file()
        && !is_a_link_to_another_kind(path, extra_exts)
}

// ─── Import graph ────────────────────────────────────────────────────────────

static IMPORT_SPECIFIER_PATTERNS: Lazy<Vec<Regex>> = Lazy::new(|| {
    vec![
        Regex::new(&format!(
            r#"import{WS}+(?:{ANY}*?from{WS}+)?['"]([^'"]+)['"]"#
        ))
        .unwrap(),
        Regex::new(&format!(
            r#"@import{WS}+(?:url\({WS}*)?['"]?([^'");{WS_CHARS}]+)['"]?{WS}*\)?"#,
            WS_CHARS = impeccable_core::js::WS_CHARS
        ))
        .unwrap(),
        Regex::new(&format!(r#"@(?:use|forward){WS}+['"]([^'"]+)['"]"#)).unwrap(),
    ]
});

/// JS: file-system.mjs#resolveImport
pub fn resolve_import(specifier: &str, from_dir: &str, file_set: &[String]) -> Option<String> {
    if !(specifier.starts_with('.') || specifier.starts_with('/')) {
        return None;
    }
    let base = jsp::resolve(from_dir, &[specifier]);
    if file_set.contains(&base) {
        return Some(base);
    }
    for ext in SCANNABLE_EXTENSIONS {
        let with_ext = format!("{base}{ext}");
        if file_set.contains(&with_ext) {
            return Some(with_ext);
        }
    }
    for ext in SCANNABLE_EXTENSIONS {
        let index_file = jsp::join(&[&base, &format!("index{ext}")]);
        if file_set.contains(&index_file) {
            return Some(index_file);
        }
    }
    None
}

/// JS: file-system.mjs#buildImportGraph. `(file, imports)` pairs in file
/// order; each import list is insertion-ordered and deduplicated (JS `Set`).
pub fn build_import_graph(files: &[String]) -> Vec<(String, Vec<String>)> {
    build_import_graph_reporting(files, &mut |_, _| {})
}

/// JS: file-system.mjs#buildImportGraph(files, onReadError). A file that
/// cannot be read is reported and left out of the graph; the caller skips it
/// for the scan too (#711).
pub fn build_import_graph_reporting(
    files: &[String],
    on_read_error: &mut dyn FnMut(&str, &std::io::Error),
) -> Vec<(String, Vec<String>)> {
    let mut graph = Vec::new();
    for file in files {
        let bytes = match std::fs::read(file) {
            Ok(c) => c,
            Err(e) => {
                on_read_error(file, &e);
                continue;
            }
        };
        // Import discovery must not reject bytes the static HTML engine
        // accepts. Actual filesystem errors still prevent the file's scan.
        let content = String::from_utf8_lossy(&bytes);
        let dir = jsp::dirname(file);
        let mut imports: Vec<String> = Vec::new();
        for pattern in IMPORT_SPECIFIER_PATTERNS.iter() {
            for m in pattern.captures_iter(&content) {
                if let Some(resolved) = resolve_import(&m[1], &dir, files) {
                    if !imports.contains(&resolved) {
                        imports.push(resolved);
                    }
                }
            }
        }
        graph.push((file.clone(), imports));
    }
    graph
}

// ─── Framework dev server detection ─────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Fingerprint {
    /// `{ header, value }`: header must be present; `value` (case-insensitive
    /// substring keyword) must match when given.
    Header {
        header: &'static str,
        value: Option<&'static str>,
    },
    /// `{ body }`: the response body must contain the (case-insensitive when
    /// `ci`) keyword.
    Body { keyword: &'static str, ci: bool },
}

#[derive(Debug, Clone, Copy)]
pub struct FrameworkConfig {
    pub name: &'static str,
    pub files: &'static [&'static str],
    pub default_port: u32,
    /// `portRe` capture group 1 is the port.
    pub port_re: &'static str,
    pub fingerprint: Fingerprint,
}

/// JS `FRAMEWORK_CONFIGS` (first match wins).
pub const FRAMEWORK_CONFIGS: &[FrameworkConfig] = &[
    FrameworkConfig {
        name: "Next.js",
        files: &["next.config.js", "next.config.mjs", "next.config.ts"],
        default_port: 3000,
        port_re: "port",
        fingerprint: Fingerprint::Header {
            header: "x-powered-by",
            value: Some("next"),
        },
    },
    FrameworkConfig {
        name: "SvelteKit",
        files: &["svelte.config.js", "svelte.config.ts"],
        default_port: 5173,
        port_re: "port",
        fingerprint: Fingerprint::Header {
            header: "x-sveltekit-page",
            value: None,
        },
    },
    FrameworkConfig {
        name: "Nuxt",
        files: &["nuxt.config.js", "nuxt.config.ts"],
        default_port: 3000,
        port_re: "port",
        fingerprint: Fingerprint::Header {
            header: "x-powered-by",
            value: Some("nuxt"),
        },
    },
    FrameworkConfig {
        name: "Vite",
        files: &["vite.config.js", "vite.config.ts", "vite.config.mjs"],
        default_port: 5173,
        port_re: "port",
        fingerprint: Fingerprint::Body {
            keyword: "@vite/client",
            ci: false,
        },
    },
    FrameworkConfig {
        name: "Astro",
        files: &["astro.config.js", "astro.config.ts", "astro.config.mjs"],
        default_port: 4321,
        port_re: "port",
        fingerprint: Fingerprint::Body {
            keyword: "astro",
            ci: true,
        },
    },
    FrameworkConfig {
        name: "Angular",
        files: &["angular.json"],
        default_port: 4200,
        port_re: "json",
        fingerprint: Fingerprint::Body {
            keyword: "ng-version",
            ci: true,
        },
    },
    FrameworkConfig {
        name: "Remix",
        files: &["remix.config.js", "remix.config.ts"],
        default_port: 3000,
        port_re: "port",
        fingerprint: Fingerprint::Header {
            header: "x-powered-by",
            value: Some("remix"),
        },
    },
];

re!(PORT_RE, format!("port{WS}*[:=]{WS}*({D}+)"));
re!(JSON_PORT_RE, format!("\"port\"{WS}*:{WS}*({D}+)"));

#[derive(Debug, Clone)]
pub struct DetectedFramework {
    pub name: &'static str,
    pub port: u32,
    pub config_path: String,
    pub fingerprint: Fingerprint,
}

/// JS: file-system.mjs#detectFrameworkConfig
pub fn detect_framework_config(dir: &str, home: Option<&std::path::Path>) -> Option<DetectedFramework> {
    let rd = std::fs::read_dir(dir).ok()?;
    let entries: Vec<String> = rd
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    for cfg in FRAMEWORK_CONFIGS {
        let Some(matched) = cfg.files.iter().find(|f| entries.iter().any(|e| e == *f)) else {
            continue;
        };
        let config_path = jsp::join(&[dir, matched]);
        let mut port = cfg.default_port;
        // The name alone tells the framework. The text is read only of a regular file that is not a link out of the
        // project: a FIFO of that name hangs the scan, and a link reads a file of the user (impeccable#79).
        let path = std::path::Path::new(&config_path);
        let readable = path.is_file()
            && found_path_stays_inside(dir.as_ref(), path, home);
        if let Some(content) = readable.then(|| read_text(&config_path)).flatten() {
            let re: &Regex = if cfg.port_re == "json" {
                &JSON_PORT_RE
            } else {
                &PORT_RE
            };
            if let Some(m) = re.captures(&content) {
                // parseInt(digits, 10): a run of ASCII digits, so a plain parse;
                // an absurdly long run overflows to Infinity in JS and would never
                // be a usable port anyway.
                port = m[1].parse::<u32>().unwrap_or(u32::MAX);
            }
        }
        return Some(DetectedFramework {
            name: cfg.name,
            port,
            config_path,
            fingerprint: cfg.fingerprint,
        });
    }
    None
}

/// JS `isPortListening` result: `{ listening: true, matched }` or `{ listening: false }`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PortProbe {
    pub listening: bool,
    pub matched: bool,
}

/// JS: file-system.mjs#isPortListening. With a fingerprint, an HTTP GET of
/// `http://localhost:${port}/` with a 2 s deadline (redirects followed) whose
/// headers / body decide `matched`; without one, a TCP connect to 127.0.0.1
/// with a 500 ms timeout.
pub fn is_port_listening(port: u32, fingerprint: Option<Fingerprint>) -> PortProbe {
    let Some(fp) = fingerprint else {
        let listening = tcp_connect("127.0.0.1", port, Duration::from_millis(500));
        return PortProbe {
            listening,
            matched: listening,
        };
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    match http_get_localhost(port, deadline) {
        None => PortProbe {
            listening: false,
            matched: false,
        },
        Some((headers, body)) => {
            match fp {
                Fingerprint::Header { header, value } => {
                    if let Some(val) = headers.iter().find(|(k, _)| k == header).map(|(_, v)| v) {
                        let ok = match value {
                            None => true,
                            Some(kw) => val.to_ascii_lowercase().contains(kw),
                        };
                        if ok {
                            return PortProbe {
                                listening: true,
                                matched: true,
                            };
                        }
                    }
                }
                Fingerprint::Body { keyword, ci } => {
                    let hit = if ci {
                        body.to_ascii_lowercase().contains(keyword)
                    } else {
                        body.contains(keyword)
                    };
                    if hit {
                        return PortProbe {
                            listening: true,
                            matched: true,
                        };
                    }
                }
            }
            PortProbe {
                listening: true,
                matched: false,
            }
        }
    }
}

fn tcp_connect(host: &str, port: u32, timeout: Duration) -> bool {
    let Ok(addrs) = (host, port as u16).to_socket_addrs() else {
        return false;
    };
    for addr in addrs {
        if TcpStream::connect_timeout(&addr, timeout).is_ok() {
            return true;
        }
    }
    false
}

/// A minimal HTTP/1.1 client for the local dev-server probe (fetch follows
/// redirects; so does this, up to 20 hops, http only). Returns lower-cased
/// header names with their values and the decoded body, or None on any error
/// or the deadline.
fn http_get_localhost(port: u32, deadline: Instant) -> Option<(Vec<(String, String)>, String)> {
    let mut host = "localhost".to_string();
    let mut port = port as u16;
    let mut path = "/".to_string();
    for _ in 0..21 {
        let (status, headers, body) = http_get_once(&host, port, &path, deadline)?;
        if (301..=303).contains(&status) || status == 307 || status == 308 {
            let Some(loc) = headers
                .iter()
                .find(|(k, _)| k == "location")
                .map(|(_, v)| v.clone())
            else {
                return Some((headers, body));
            };
            if let Some(rest) = loc.strip_prefix("http://") {
                let (hp, p) = match rest.find('/') {
                    Some(i) => (&rest[..i], rest[i..].to_string()),
                    None => (rest, "/".to_string()),
                };
                let (h, pt) = match hp.rsplit_once(':') {
                    Some((h, pt)) => (h.to_string(), pt.parse::<u16>().ok()?),
                    None => (hp.to_string(), 80),
                };
                host = h;
                port = pt;
                path = p;
            } else if loc.starts_with('/') {
                path = loc;
            } else {
                // https or a relative form this probe does not follow.
                return None;
            }
            continue;
        }
        return Some((headers, body));
    }
    None
}

// (status, headers, body): a private one-use tuple, not worth an alias.
#[allow(clippy::type_complexity)]
fn http_get_once(
    host: &str,
    port: u16,
    path: &str,
    deadline: Instant,
) -> Option<(u16, Vec<(String, String)>, String)> {
    let remaining = deadline.checked_duration_since(Instant::now())?;
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs().ok()?.collect();
    let mut stream = None;
    for addr in addrs {
        let remaining = deadline.checked_duration_since(Instant::now())?;
        if let Ok(s) = TcpStream::connect_timeout(&addr, remaining) {
            stream = Some(s);
            break;
        }
    }
    let mut stream = stream?;
    let _ = stream.set_read_timeout(Some(remaining));
    let _ = stream.set_write_timeout(Some(remaining));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nUser-Agent: impeccable\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        if Instant::now() >= deadline {
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => return None,
        }
    }
    let split = find_header_end(&buf)?;
    let head = String::from_utf8_lossy(&buf[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status_line = lines.next()?;
    let status: u16 = status_line.split_whitespace().nth(1)?.parse().ok()?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let raw_body = &buf[split + 4..];
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    let body_bytes = if chunked {
        dechunk(raw_body)
    } else {
        raw_body.to_vec()
    };
    Some((
        status,
        headers,
        String::from_utf8_lossy(&body_bytes).into_owned(),
    ))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn dechunk(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < body.len() {
        let Some(line_end) = body[i..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = String::from_utf8_lossy(&body[i..i + line_end]).into_owned();
        let size = usize::from_str_radix(size_str.split(';').next().unwrap_or("0").trim(), 16)
            .unwrap_or(0);
        if size == 0 {
            break;
        }
        let start = i + line_end + 2;
        let end = (start + size).min(body.len());
        out.extend_from_slice(&body[start..end]);
        i = end + 2;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temp directory removed when the test ends.
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch() -> Scratch {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let d = std::env::temp_dir().join(format!(
            "impeccable-walk-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }

    /// impeccable#163: the extensions of the config are names of a scan too.
    #[cfg(unix)]
    #[test]
    fn a_link_with_a_configured_extension_leads_to_its_own_kind() {
        let s = scratch();
        let at = |name: &str| s.0.join(name).to_string_lossy().into_owned();
        std::fs::write(at(".env"), "SECRET").unwrap();
        std::fs::write(at("page.html.erb"), "<p>").unwrap();
        std::os::unix::fs::symlink(at(".env"), at("leak.html.erb")).unwrap();
        std::os::unix::fs::symlink(at("page.html.erb"), at("alias.html.erb")).unwrap();
        let erb = [ExtensionEntry { ext: ".html.erb".into(), engine: "html".into() }];
        let files = walk_dir_reporting(&s.0.to_string_lossy(), &erb, None, &mut |_, _| {});
        let mut names: Vec<String> = files.iter().map(|f| jsp::basename(f)).collect();
        names.sort();
        assert_eq!(names, ["alias.html.erb", "page.html.erb"]);
        assert!(is_a_link_to_another_kind(at("leak.html.erb").as_ref(), &erb), "named itself");
    }

    #[cfg(unix)]
    #[test]
    fn only_files_inside_the_scan_root_are_candidates() {
        // impeccable#31: a checked-out `leak.css -> <outside>` was read and its matching lines echoed as snippets.
        use std::os::unix::fs::symlink;
        let s = scratch();
        std::fs::create_dir_all(s.0.join("outside")).unwrap();
        std::fs::write(s.0.join("outside/token.css"), "SECRET-TOKEN").unwrap();
        let root = s.0.join("repo");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.css"), ".a{}").unwrap();
        symlink(s.0.join("outside/token.css"), root.join("src/leak.css")).unwrap();
        symlink(root.join("src/app.css"), root.join("src/alias.css")).unwrap(); // in-repo: kept
        symlink(root.join("no-such.css"), root.join("src/dangling.css")).unwrap();
        symlink(root.join("src"), root.join("linked-dir.css")).unwrap(); // a directory
        let made_fifo = std::process::Command::new("mkfifo")
            .arg(root.join("src/pipe.css"))
            .status()
            .is_ok_and(|st| st.success());
        assert!(
            made_fifo,
            "mkfifo is needed: without it the FIFO case would pass unchecked"
        );
        let files = walk_dir(&root.to_string_lossy());
        let names: Vec<String> = files.iter().map(|f| jsp::basename(f)).collect();
        assert_eq!(names, ["alias.css", "app.css"], "{files:?}");
        // The root is canonicalized: scanned through a symlink to it, the in-repo symlink still counts as inside.
        symlink(&root, s.0.join("root-link")).unwrap();
        let files = walk_dir(&s.0.join("root-link").to_string_lossy());
        let names: Vec<String> = files.iter().map(|f| jsp::basename(f)).collect();
        assert_eq!(names, ["alias.css", "app.css"], "{files:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_utf8_is_not_read_through_its_lossy_twin() {
        // `a\xff.css` decodes lossily to `a\u{FFFD}.css`, which is a symlink to a file outside the root.
        use std::os::unix::ffi::OsStrExt;
        let s = scratch();
        std::fs::create_dir_all(s.0.join("outside")).unwrap();
        std::fs::write(s.0.join("outside/token.css"), "SECRET-TOKEN").unwrap();
        let root = s.0.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(std::ffi::OsStr::from_bytes(b"a\xff.css")), ".a{}").unwrap();
        std::os::unix::fs::symlink(s.0.join("outside/token.css"), root.join("a\u{FFFD}.css"))
            .unwrap();
        std::fs::write(root.join("b.css"), ".b{}").unwrap();
        let files = walk_dir(&root.to_string_lossy());
        let names: Vec<String> = files.iter().map(|f| jsp::basename(f)).collect();
        assert_eq!(names, ["b.css"], "{files:?}");
    }

    #[cfg(unix)]
    #[test]
    fn a_framework_config_is_read_only_inside_the_project() {
        let s = scratch();
        let root = s.0.join("repo");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(s.0.join("outside.js"), "port: 4444").unwrap();
        let port = |dir: &std::path::Path| {
            detect_framework_config(&dir.to_string_lossy(), None).map(|f| (f.name, f.port))
        };
        let config = root.join("next.config.js");
        std::fs::write(&config, "port: 4444").unwrap();
        assert_eq!(port(&root), Some(("Next.js", 4444)));
        std::fs::remove_file(&config).unwrap();
        std::os::unix::fs::symlink(s.0.join("outside.js"), &config).unwrap();
        assert_eq!(port(&root), Some(("Next.js", 3000)));
        std::fs::remove_file(&config).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&config).status();
        assert!(made.is_ok_and(|st| st.success()), "mkfifo is needed");
        assert_eq!(port(&root), Some(("Next.js", 3000)));
    }

    #[test]
    fn extensions() {
        assert!(has_scannable_extension("a.blade.php"));
        assert!(has_scannable_extension("A.HTML"));
        assert!(!has_scannable_extension("a.php"));
        assert!(is_html_path("/x/y.HTM"));
        let entry = |ext: &str, engine: &str| ExtensionEntry {
            ext: ext.to_string(),
            engine: engine.to_string(),
        };
        let erb = vec![entry(".html.erb", "html")];
        assert!(!has_scannable_extension("first.html.erb"));
        assert!(has_scannable_extension_with("first.html.erb", &erb));
        assert!(has_scannable_extension_with("A.HTML.ERB", &erb));
        assert!(!has_scannable_extension_with("notes.txt", &erb));
        assert!(uses_html_engine("/x/first.html.erb", &erb));
        assert!(!uses_html_engine("/x/first.html", &[entry(".html", "text")]));
        assert!(!uses_html_engine("/x/a.vue", &erb));
        assert!(uses_html_engine("/x/a.HTM", &[]));
    }

    #[test]
    fn imports() {
        // Paths in the platform's own form: the resolver joins with Node's
        // `path` semantics for the host, so a POSIX root would never match the
        // file set on Windows.
        let root = if cfg!(windows) { "C:\\p" } else { "/p" };
        let a = jsp::join(&[root, "a.tsx"]);
        let b_index = jsp::join(&[root, "b", "index.css"]);
        let files = vec![a.clone(), b_index.clone()];
        assert_eq!(resolve_import("./a", root, &files).as_deref(), Some(a.as_str()));
        assert_eq!(resolve_import("./b", root, &files).as_deref(), Some(b_index.as_str()));
        assert_eq!(resolve_import("react", root, &files), None);
    }
}
