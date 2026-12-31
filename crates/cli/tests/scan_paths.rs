//! What `impeccable detect` and `impeccable signals` do with a link that leads out of a project (impeccable#79), and
//! with a linked stylesheet above the scanned directory (impeccable#77), by the binary itself.
#![cfg(unix)]

use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `home/repo` is a checkout; `data` lies beside the home. `SLOP` is text that `detect` reports with a snippet.
const SLOP: &str = ".s3cret { border-left: 4px solid #6366f1; border-radius: 12px; }\n";

fn scratch(name: &str) -> (Scratch, PathBuf, PathBuf) {
    let d = std::env::temp_dir().join(format!("impeccable-scanpaths-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let repo = d.join("home/repo");
    std::fs::create_dir_all(repo.join("lib")).unwrap();
    std::fs::create_dir_all(d.join("data")).unwrap();
    let d = std::fs::canonicalize(&d).unwrap();
    let repo = d.join("home/repo");
    std::fs::write(d.join("data/token.css"), SLOP).unwrap();
    std::fs::write(repo.join("lib/app.css"), SLOP).unwrap();
    let git = Command::new("git").args(["init", "-q"]).current_dir(&repo).status().unwrap();
    assert!(git.success());
    let home = d.join("home");
    (Scratch(d), home, repo)
}

/// Exit code, stdout, stderr.
fn run(home: &Path, cwd: &Path, args: &[&str], stdin: Option<&str>) -> (i32, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_impeccable"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), stdin.unwrap_or("").as_bytes()).unwrap();
    // A scan that hangs is a failure here, and not a timeout of the whole run.
    let (id, (done, ended)) = (child.id().to_string(), std::sync::mpsc::channel::<()>());
    let watch = std::thread::spawn(move || {
        let hangs = ended.recv_timeout(std::time::Duration::from_secs(60)).is_err();
        if hangs {
            let _ = Command::new("kill").args(["-9", &id]).status();
        }
        hangs
    });
    let out = child.wait_with_output().unwrap();
    let _ = done.send(());
    assert!(!watch.join().unwrap(), "{args:?} {stdin:?}: no end after 60 s");
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (out.status.code().unwrap_or(-1), text(&out.stdout), text(&out.stderr))
}

#[test]
fn detect_refuses_a_link_of_the_project_that_leads_out() {
    let (s, home, repo) = scratch("links");
    let data = s.0.join("data");
    // The control: the same text is reported when it is named by its own path, and through a link inside.
    symlink("lib/app.css", repo.join("alias.css")).unwrap();
    for target in [data.join("token.css"), repo.join("alias.css"), repo.join("lib")] {
        let (_, out, err) = run(&home, &repo, &["detect", "--json", target.to_str().unwrap()], None);
        assert!(out.contains("4px solid"), "{target:?}: {out} {err}");
    }
    symlink(data.join("token.css"), repo.join("leak.css")).unwrap();
    symlink(&data, repo.join("src")).unwrap();
    let real = data.to_str().unwrap();
    for target in ["leak.css", "src", "src/token.css"] {
        let (code, out, err) = run(&home, &repo, &["detect", "--json", target], None);
        assert!(!out.contains("4px solid"), "{target}: {out}");
        assert!(err.contains("leads out of it") && err.contains(real), "{target}: {err}");
        assert_eq!(code, 1, "{target}: a target that was not scanned is a failure");
    }
    // One refused target does not stop the others.
    let (_, out, _) = run(&home, &repo, &["detect", "--json", "leak.css", "lib"], None);
    assert!(out.contains("app.css") && !out.contains("leak.css"), "{out}");
    // The hook's form: a path in JSON on stdin.
    let event = |f: &str| format!(r#"{{"tool_input":{{"file_path":"{}"}}}}"#, repo.join(f).display());
    let (_, out, _) = run(&home, &repo, &["detect", "--json"], Some(&event("alias.css")));
    assert!(out.contains("4px solid"), "{out}");
    let (_, out, err) = run(&home, &repo, &["detect", "--json"], Some(&event("leak.css")));
    assert!(!out.contains("4px solid") && err.contains("leads out of it"), "{out} {err}");
    // `..` after a link is what the system makes of it, not what the text says.
    std::fs::create_dir_all(data.join("deep")).unwrap();
    symlink(data.join("deep"), repo.join("dir")).unwrap();
    std::fs::write(repo.join("token.css"), "").unwrap();
    let (_, out, err) = run(&home, &repo, &["detect", "--json"], Some(&event("dir/../token.css")));
    assert!(!out.contains("4px solid") && err.contains("leads out of it"), "{out} {err}");
    // A file URL is asked before any browser starts.
    for form in ["leak.css", "leak.css#top", "leak.css?v=1#top", "lib/../leak.css", "%6Ceak.css"] {
        let url = format!("file://{}/{form}", repo.display());
        let (code, _, err) = run(&home, &repo, &["detect", "--json", &url], None);
        assert!(code == 1 && err.contains("leads out of it"), "{form}: {err}");
    }
    for url in [format!("file://host{}/leak.css", repo.display()), format!("file://{}/gone.css", repo.display())] {
        let (code, _, err) = run(&home, &repo, &["detect", "--json", &url], None);
        assert!(code == 1 && err.contains("no such file on this machine"), "{url}: {err}");
    }
    // A link to a file that is not scanned by its own name, though it stays in the project: as a target and in a walk.
    std::fs::create_dir_all(repo.join("kinds")).unwrap();
    std::fs::write(repo.join("kinds/.env"), SLOP).unwrap();
    symlink(".env", repo.join("kinds/app.css")).unwrap();
    let (code, out, err) = run(&home, &repo, &["detect", "--json", "kinds/app.css"], None);
    assert!(code == 1 && !out.contains("4px solid") && err.contains("of another kind"), "{out} {err}");
    let (_, out, _) = run(&home, &repo, &["detect", "--json", "kinds"], None);
    assert!(!out.contains("4px solid"), "{out}");
    std::fs::write(repo.join("kinds/real.pcss"), SLOP).unwrap();
    symlink("real.pcss", repo.join("kinds/site.css")).unwrap();
    let (_, out, err) = run(&home, &repo, &["detect", "--json", "kinds"], None);
    assert!(out.contains("site.css") && !out.contains("app.css"), "{out} {err}");
    // A site without a marker is held to the cwd.
    let site = home.join("plain/site");
    std::fs::create_dir_all(&site).unwrap();
    symlink(data.join("token.css"), site.join("main.css")).unwrap();
    let (code, out, err) = run(&home, &site, &["detect", "--json", "main.css"], None);
    assert!(code == 1 && !out.contains("4px solid") && err.contains("leads out of it"), "{out} {err}");
    // An ignored file is skipped, as before, and is no failure.
    std::fs::create_dir_all(repo.join(".impeccable")).unwrap();
    std::fs::write(repo.join(".impeccable/config.json"), r#"{"detector":{"ignoreFiles":["leak.css"]}}"#).unwrap();
    let (code, _, err) = run(&home, &repo, &["detect", "--json", "leak.css"], None);
    assert!(code == 0 && err.is_empty(), "{code} {err}");
    // A walk through more than one project: a link of the checkout does not leave it.
    let work = home.join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::rename(&repo, work.join("repo")).unwrap();
    std::fs::write(work.join("beside.css"), SLOP).unwrap();
    symlink("../beside.css", work.join("repo/near.css")).unwrap();
    let (_, out, _) = run(&home, &work, &["detect", "--json", "."], None);
    assert!(out.contains("work/beside.css") && !out.contains("near.css"), "{out}");
    // A link that lies in no project is the user's own, and a dotfiles repo makes no project of the home.
    std::fs::create_dir_all(home.join(".git")).unwrap();
    symlink(&data, home.join("site")).unwrap();
    let (_, out, err) = run(&home, &home, &["detect", "--json", "site"], None);
    assert!(out.contains("4px solid"), "{out} {err}");
}

#[test]
fn a_file_that_never_ends_does_not_hang_the_scan() {
    let (_s, home, repo) = scratch("endless");
    std::fs::create_dir_all(repo.join(".impeccable")).unwrap();
    for name in [".impeccable/config.json", "DESIGN.md", "endless.css"] {
        symlink("/dev/zero", repo.join(name)).unwrap();
    }
    let fifo = Command::new("mkfifo").arg(repo.join("pipe.css")).status().unwrap();
    assert!(fifo.success());
    symlink("/dev/stdout", repo.join("out.css")).unwrap();
    let (_, out, err) = run(&home, &repo, &["detect", "--json", "lib"], None);
    assert!(out.contains("4px solid"), "{out} {err}");
    // The same by name: a pipe is no regular file, and nothing on the disk is where `out.css` leads.
    for (name, why) in [("pipe.css", "not a regular file"), ("out.css", "cannot be told")] {
        let (code, _, err) = run(&home, &repo, &["detect", "--json", name], None);
        assert!(code == 1 && err.contains(why), "{name}: {code} {err}");
    }
    // `/proc/self/pagemap` is a regular file by its type, and has no end in practice.
    if cfg!(target_os = "linux") {
        std::fs::remove_file(repo.join("DESIGN.md")).unwrap();
        symlink("/proc/self/pagemap", repo.join("DESIGN.md")).unwrap();
        let (_, out, err) = run(&home, &repo, &["detect", "--json", "lib"], None);
        assert!(out.contains("4px solid"), "{out} {err}");
    }
    // `/dev/stdout` is a pipe here: a read of it waits for the process itself.
    symlink("/dev/stdout", repo.join("PRODUCT.md")).unwrap();
    for name in [".impeccable/config.json", "DESIGN.md"] {
        std::fs::remove_file(repo.join(name)).unwrap();
        symlink("/dev/stdout", repo.join(name)).unwrap();
    }
    for args in [&["detect", "--json", "lib"][..], &["signals"], &["context"]] {
        let (code, out, err) = run(&home, &repo, args, None);
        assert!(code >= 0 && !out.is_empty(), "{args:?}: {code} {out} {err}");
    }
    // The hook, after an edit of a file and of a link that has no end.
    for name in ["lib/app.css", "out.css", "pipe.css"] {
        let event = format!(
            r#"{{"session_id":"s","cwd":"{0}","hook_event_name":"PostToolUse","tool_name":"Edit","tool_input":{{"file_path":"{0}/{name}"}}}}"#,
            repo.display()
        );
        let (code, _, err) = run(&home, &repo, &["hook"], Some(&event));
        assert!(code >= 0, "{name}: {code} {err}");
    }
    for name in ["pipe.css", "out.css", "endless.css"] {
        let event = format!(r#"{{"tool_input":{{"file_path":"{}"}}}}"#, repo.join(name).display());
        let (code, _, err) = run(&home, &repo, &["detect", "--json"], Some(&event));
        assert!(code == 1 && err.contains("cannot scan"), "{name}: {code} {err}");
    }
}

#[test]
fn signals_offers_no_target_that_leads_out() {
    let (s, home, repo) = scratch("signals");
    let targets = || {
        let (_, out, err) = run(&home, &repo, &["signals"], None);
        let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out} {err}"));
        v["scan"]["targets"].to_string()
    };
    symlink(s.0.join("data/token.css"), repo.join("leak.css")).unwrap();
    symlink("lib/app.css", repo.join("alias.css")).unwrap();
    let t = targets();
    assert!(t.contains("alias.css") && !t.contains("leak.css"), "{t}");
    // Nothing changed that can be scanned: the directories, picked by name.
    std::fs::remove_file(repo.join("alias.css")).unwrap();
    symlink("..", repo.join("src")).unwrap();
    std::fs::create_dir_all(repo.join("app")).unwrap();
    assert_eq!(targets(), r#"["app"]"#);
}

#[test]
fn what_is_picked_by_name_does_not_leave_a_directory_of_the_home() {
    // The home has a dotfiles repo. That makes no project of `plain`, so `plain` itself is the bound.
    let (_s, home, _) = scratch("home");
    std::fs::create_dir_all(home.join(".git")).unwrap();
    std::fs::create_dir_all(home.join("plain/app")).unwrap();
    std::fs::create_dir_all(home.join("private")).unwrap();
    std::fs::write(home.join("private/port.js"), "port: 45871").unwrap();
    symlink("../private", home.join("plain/src")).unwrap();
    symlink("../private/port.js", home.join("plain/next.config.js")).unwrap();
    let (_, out, err) = run(&home, &home.join("plain"), &["signals"], None);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out} {err}"));
    let targets = v["scan"]["targets"].to_string();
    assert!(targets.contains("app") && !targets.contains("src"), "{targets}");
    let (_, _, err) = run(&home, &home.join("plain"), &["detect", "."], None);
    assert!(err.contains("Next.js") && !err.contains("45871"), "{err}");
}

#[test]
fn a_page_does_not_read_a_stylesheet_above_the_scanned_directory() {
    let (_s, home, repo) = scratch("above");
    std::fs::create_dir_all(repo.join("pages")).unwrap();
    std::fs::write(
        repo.join("pages/index.html"),
        r#"<html><head><link rel="stylesheet" href="../lib/app.css"></head><body><div class="s3cret">x</div></body></html>"#,
    )
    .unwrap();
    let said = "outside of the scanned directory";
    // In the project, a scan of its `pages` reads the project's stylesheets. For a file named from elsewhere too.
    let page = repo.join("pages/index.html");
    for (cwd, target) in [(&repo, repo.join("pages")), (&repo, page.clone()), (&home, page)] {
        let (_, out, err) = run(&home, cwd, &["detect", "--json", target.to_str().unwrap()], None);
        assert!(!err.contains(said) && !err.contains("could not read"), "{cwd:?} {target:?}: {err}");
        // Only the stylesheet gives this finding.
        assert!(out.contains("\"side-tab\""), "{cwd:?} {target:?}: {out}");
    }
    for cwd in [repo.join("pages"), home.clone()] {
        let (_, out, err) = run(&home, &cwd, &["detect", "--json", repo.join("pages").to_str().unwrap()], None);
        assert!(err.contains(said) && !out.contains("side-tab"), "{cwd:?}: {out} {err}");
    }
}
