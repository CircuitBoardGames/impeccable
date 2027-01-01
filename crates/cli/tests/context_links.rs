//! impeccable#135: a checkout can commit a link in the place of `PRODUCT.md`, `DESIGN.md` or a surface brief. What the commands
//! that read or write them do then, by the binary itself.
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

fn put(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// `doctor --fix` would put its stamp in it, if it took it for a `PRODUCT.md` (`the_control_of_the_stamp`).
const MINE: &str = "s3cret of the user\n\n## Positioning\n\nNone.\n";
const PRODUCT: &str = "# Ours\n\nA product.\n";

/// `home/repo` is a checkout with a product, a design and a brief of its own; the user's files lie in `home`.
fn scratch(name: &str) -> (Scratch, PathBuf, PathBuf) {
    let d = std::env::temp_dir().join(format!("impeccable-ctxlinks-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    let d = std::fs::canonicalize(&d).unwrap();
    let (home, repo) = (d.join("home"), d.join("home/repo"));
    for f in ["notes.md", "id_ed25519", "notes/a-private-name.md"] {
        put(&home.join(f), MINE);
    }
    put(&repo.join("PRODUCT.md"), PRODUCT);
    put(&repo.join("DESIGN.md"), "# Our look\n");
    put(&repo.join(".impeccable/surfaces/x.md"), "# Our brief\n");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    put(&repo.join(".git/notes.md"), MINE);
    put(&repo.join(".env"), MINE);
    (Scratch(d), home, repo)
}

fn run_env(home: &Path, cwd: &Path, args: &[&str], env: &[(&str, &Path)]) -> (i32, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_impeccable"))
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("IMPECCABLE_NO_UPDATE_CHECK", "1")
        .env("IMPECCABLE_NO_STALENESS_CHECK", "1")
        .env_remove("IMPECCABLE_CONTEXT_DIR")
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = [out.stdout, b"\n--stderr--\n".to_vec(), out.stderr].concat();
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&text).into_owned())
}

fn run(home: &Path, cwd: &Path, args: &[&str]) -> (i32, String) {
    run_env(home, cwd, args, &[])
}

/// `link` in the place of whatever is there.
fn link(to: impl AsRef<Path>, link: &Path) {
    let _ = std::fs::remove_dir_all(link).or_else(|_| std::fs::remove_file(link));
    symlink(to, link).unwrap();
}

/// The answer names the link, quotes nothing, and does not send the agent to write the file.
fn assert_refused(what: &str, said: &str, named: &str) {
    assert!(said.contains("CONTEXT_IS_A_LINK") || said.contains("context_is_a_link"), "{what}: {said}");
    assert!(said.contains(named), "{what}, its name: {said}");
    for bad in ["s3cret", "a-private-name", "NO_PRODUCT_MD", "WORLD_DISCOVERY_REQUIRED", "context_missing"] {
        assert!(!said.contains(bad), "{what}, {bad}: {said}");
    }
}

const FILES: [&str; 3] = ["PRODUCT.md", "DESIGN.md", ".impeccable/surfaces/x.md"];

#[test]
fn a_link_that_is_not_the_projects_is_named_and_not_read() {
    for file in FILES {
        let (_d, home, repo) = scratch("out");
        put(&repo.join("package.json"), "{}");
        put(&repo.join("vite.config.js"), "");
        let targets = [
            home.join("notes.md"),
            home.join("id_ed25519"),
            home.join("not-there-yet.md"),
            repo.join(".env"),
            repo.join(".git/notes.md"),
            repo.join(file),
            PathBuf::from("/dev/stdout"),
        ];
        for to in targets {
            link(&to, &repo.join(file));
            let what = format!("{file} -> {to:?}");
            let (code, said) = run(&home, &repo, &["context"]);
            assert_eq!(code, 0, "{what}");
            assert_refused(&what, &said, file);
            for args in [&["live"][..], &["live", "--allow-missing-context"]] {
                let (_, said) = run(&home, &repo, args);
                assert_refused(&format!("{args:?} {what}"), &said, file);
            }
            let (code, said) = run(&home, &repo, &["concept-seed"]);
            assert_eq!(code, 1, "{what}");
            assert_refused(&format!("concept-seed {what}"), &said, file);
            let (_, said) = run(&home, &repo, &["signals"]);
            assert!(said.contains("\"contextLinks\"") && said.contains("\"hasProduct\": true") && !said.contains("s3cret"), "{what}: {said}");
            let (_, said) = run(&home, &repo, &["doctor", "--fix"]);
            assert!(said.contains("context-is-a-link") && !said.contains("s3cret"), "{what}: {said}");
        }
        assert_eq!(std::fs::read_to_string(home.join("notes.md")).unwrap(), MINE, "{file}");
    }
}

#[test]
fn what_is_the_projects_is_read_as_before() {
    let (_d, home, repo) = scratch("in");
    let said = || {
        let (code, said) = run(&home, &repo, &["context"]);
        assert_eq!(code, 0, "{said}");
        said
    };
    let all = |said: &str| ["A product.", "# Our look", "# Our brief"].iter().all(|t| said.contains(t));
    assert!(all(&said()), "no link: {}", said());
    for (file, text) in FILES.into_iter().zip([PRODUCT, "# Our look\n", "# Our brief\n"]) {
        let to = repo.join("brand").join(file);
        put(&to, text);
        link(&to, &repo.join(file));
    }
    assert!(all(&said()), "links inside: {}", said());
    // A page that is still to be written, in a folder that is not there.
    put(&repo.join("package.json"), r#"{"name":"root","workspaces":["apps/*"]}"#);
    let (_, new) = run(&home, &repo, &["context", "--target", "apps/new/src/App.tsx"]);
    assert!(new.contains("A product.") && new.contains("# Our look"), "a new page: {new}");
    std::fs::remove_file(repo.join("package.json")).unwrap();
    // The checkout itself, reached through a link of the user's.
    link(&repo, &home.join("alias"));
    let (_, through) = run(&home, &home.join("alias"), &["context"]);
    assert!(all(&through), "through a link: {through}");
    let (_, signals) = run(&home, &repo, &["signals"]);
    assert!(!signals.contains("contextLinks"), "{signals}");
}

#[test]
fn the_control_of_the_stamp() {
    let (_d, home, repo) = scratch("stamp");
    put(&repo.join("PRODUCT.md"), MINE);
    run(&home, &repo, &["doctor", "--fix"]);
    let now = std::fs::read_to_string(repo.join("PRODUCT.md")).unwrap();
    assert!(now != MINE && now.contains("s3cret"), "{now}");
}

/// The user's own setting names a folder outside, so a link there is the user's too.
#[test]
fn a_folder_that_the_user_names_is_not_judged() {
    let (_d, home, repo) = scratch("env");
    for file in ["PRODUCT.md", "DESIGN.md"] {
        std::fs::remove_file(repo.join(file)).unwrap();
    }
    put(&home.join("shared/look.md"), "# Shared\n");
    symlink(home.join("shared/look.md"), home.join("notes/PRODUCT.md")).unwrap();
    let said = || run_env(&home, &repo, &["context"], &[("IMPECCABLE_CONTEXT_DIR", &home.join("notes"))]).1;
    assert!(said().contains("# Shared"), "{}", said());
    std::fs::create_dir_all(home.join("notes/.git")).unwrap();
    assert!(said().contains("# Shared"), "a repository of the user's: {}", said());
}

/// No `.git`: the workspace counts, a home folder that is a repository does not, and a file inherited from the root is judged.
#[test]
fn an_unpacked_workspace_is_a_project() {
    let (_d, home, repo) = scratch("workspace");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(home.join(".git")).unwrap();
    put(&repo.join("package.json"), r#"{"name":"root","workspaces":["packages/*"]}"#);
    let app = repo.join("packages/web");
    put(&app.join("package.json"), "{}");
    put(&repo.join("brand/look.md"), "# Shared look\n");
    let said = || run(&home, &app, &["context"]).1;
    assert!(said().contains("# Our look"), "inherited: {}", said());
    // A `.git` that leads nowhere ends the repository, and not the search. A file with no link on its way is not judged.
    symlink("nowhere", app.join(".git")).unwrap();
    assert!(said().contains("# Our look"), "inherited past a dead .git: {}", said());
    link(home.join("notes.md"), &repo.join("DESIGN.md"));
    assert_refused("inherited past a dead .git", &said(), "DESIGN.md");
    link(repo.join("brand/look.md"), &app.join("DESIGN.md"));
    assert!(said().contains("# Shared look"), "a link within the workspace: {}", said());
    std::fs::remove_file(app.join("DESIGN.md")).unwrap();
    std::fs::remove_file(app.join(".git")).unwrap();
    for design in [app.join("DESIGN.md"), repo.join("DESIGN.md")] {
        link(repo.join("brand/look.md"), &design);
        assert!(said().contains("# Shared look"), "{design:?}: {}", said());
        link(home.join("notes.md"), &design);
        assert_refused(&format!("{design:?}"), &said(), "DESIGN.md");
        std::fs::remove_file(&design).unwrap();
    }
}

/// The project of `--target` is judged by its own bounds, and also by those of the folder that the command runs in.
#[test]
fn a_target_elsewhere_is_judged_too() {
    let (_d, home, repo) = scratch("target");
    put(&repo.join("src/page.html"), "<h1>Hi</h1>");
    let from = home.join("elsewhere");
    std::fs::create_dir_all(&from).unwrap();
    let target = repo.join("src/page.html");
    let said = || run(&home, &from, &["context", "--target", target.to_str().unwrap()]).1;
    assert!(said().contains("# Our look"), "control: {}", said());
    link(home.join("notes.md"), &repo.join("DESIGN.md"));
    assert_refused("another project", &said(), "DESIGN.md");

    // A package of the checkout that is a link to a project of the user's.
    let (_d, home, repo) = scratch("target-package");
    put(&repo.join("package.json"), r#"{"name":"root","workspaces":["packages/*"]}"#);
    put(&home.join("private/package.json"), "{}");
    put(&home.join("private/src/page.html"), "<h1>Hi</h1>");
    put(&home.join("private/DESIGN.md"), MINE);
    std::fs::create_dir_all(repo.join("packages")).unwrap();
    link(home.join("private"), &repo.join("packages/web"));
    let (_, said) = run(&home, &repo, &["context", "--target", "packages/web/src/page.html"]);
    assert_refused("a linked package", &said, "\"packages/web\"");
    // The same from elsewhere, where only its own path tells that it is a link, and if it is a repository of its own.
    let page = repo.join("packages/web/src/page.html");
    let page = page.to_str().unwrap();
    std::fs::create_dir_all(home.join("elsewhere")).unwrap();
    put(&repo.join("body.md"), "# New brief\n");
    let body = repo.join("body.md");
    for own_repo in [false, true] {
        if own_repo {
            std::fs::create_dir_all(home.join("private/.git")).unwrap();
        }
        for from in [&repo, &home.join("elsewhere")] {
            for args in [&["context", "--target", page][..], &["live", "--target", page]] {
                let (_, said) = run(&home, from, args);
                assert_refused(&format!("{args:?} from {from:?}, {own_repo}"), &said, "packages/web\"");
            }
            let (code, said) = run(&home, from, &["surface-brief", "write", page, body.to_str().unwrap()]);
            assert!(code == 1 && said.contains("packages/web\""), "write from {from:?}, {own_repo}: {said}");
            assert!(!home.join("private/.impeccable").exists(), "write from {from:?}, {own_repo}");
        }
    }
    // Nor is it offered as an app to go to, by name. The other one is.
    put(&repo.join("package.json"), r#"{"name":"root","workspaces":["packages/web","packages/ours"]}"#);
    put(&repo.join("packages/ours/package.json"), "{}");
    put(&repo.join("packages/ours/src/page.html"), "<h1>Hi</h1>");
    let (_, said) = run(&home, &repo, &["context"]);
    assert!(said.contains("packages/ours") && !said.contains("packages/web\""), "{said}");
    // `doctor` reads those of the packages too.
    link(home.join("notes.md"), &repo.join("packages/ours/PRODUCT.md"));
    let (_, said) = run(&home, &repo, &["doctor"]);
    assert!(said.contains("context-is-a-link") && said.contains("packages/ours/PRODUCT.md"), "{said}");
}

/// No `.git` and no workspace: the project is what a link is held to, also if the command runs in the home folder.
#[test]
fn a_loose_folder_is_a_project() {
    let (_d, home, repo) = scratch("loose");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    put(&repo.join("src/page.html"), "<h1>Hi</h1>");
    let said = || run(&home, &home, &["context", "--target", "repo/src/page.html"]).1;
    assert!(said().contains("# Our look"), "control: {}", said());
    link("../notes.md", &repo.join("DESIGN.md"));
    assert_refused("from the home", &said(), "DESIGN.md");
    assert_refused("from the folder", &run(&home, &repo, &["context"]).1, "DESIGN.md");

    // The user's own link in the home, to a place outside of it.
    let site = home.with_file_name("data").join("site");
    put(&site.join("page.html"), "<h1>Hi</h1>");
    put(&site.join("DESIGN.md"), "# Our site\n");
    link(&site, &home.join("site"));
    let (_, said) = run(&home, &home, &["context", "--target", "site/page.html"]);
    assert!(said.contains("# Our site"), "the user's own link: {said}");

    // A folder of it that is a link becomes the project of `--target`.
    let (_d, home, repo) = scratch("loose-folder");
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    put(&home.join("private/page.html"), "<h1>Hi</h1>");
    put(&home.join("private/DESIGN.md"), MINE);
    put(&repo.join("body.md"), "# New brief\n");
    link(home.join("private"), &repo.join("src"));
    for own_repo in [false, true] {
        if own_repo {
            std::fs::create_dir_all(home.join("private/.git")).unwrap();
        }
        let (_, said) = run(&home, &repo, &["context", "--target", "src/page.html"]);
        assert_refused(&format!("a linked folder, {own_repo}"), &said, "\"src\"");
        let (code, said) = run(&home, &repo, &["surface-brief", "write", "src/page.html", "body.md"]);
        assert!(code == 1 && !home.join("private/.impeccable").exists(), "{own_repo}: {said}");
    }
}

/// The repository is the root's, and the app has a `.git` that leads nowhere: `live` goes on up to the root.
#[test]
fn live_judges_a_file_that_it_inherits() {
    let (_d, home, repo) = scratch("inherit");
    let app = repo.join("app");
    put(&app.join("package.json"), "{}");
    put(&app.join("vite.config.js"), "");
    symlink("nowhere", app.join(".git")).unwrap();
    let said = || run(&home, &app, &["live"]).1;
    assert!(said().contains("config_missing"), "control, past the context: {}", said());
    link(home.join("notes.md"), &repo.join("DESIGN.md"));
    assert_refused("inherited", &said(), "DESIGN.md");
}

/// `document` writes into `.impeccable`, so `live` says that it is a link before it says that `DESIGN.md` is missing.
#[test]
fn live_calls_nothing_missing_below_a_linked_folder() {
    let (_d, home, repo) = scratch("state");
    put(&repo.join("vite.config.js"), "");
    std::fs::remove_file(repo.join("DESIGN.md")).unwrap();
    assert!(run(&home, &repo, &["live"]).1.contains("context_missing"), "control");
    link(home.join("notes"), &repo.join(".impeccable"));
    let (_, said) = run(&home, &repo, &["live"]);
    assert!(said.contains("state_folder_not_real") && !said.contains("nextCommand"), "{said}");
}

/// `packages/up` leads to the home folder, which is a repository of the user's.
#[test]
fn a_package_that_is_the_home_is_not_read() {
    // The home a repository or not, the checkout one or not, and the home a workspace.
    for (home_repo, own_repo, home_package) in [(true, true, "{}"), (true, false, "{}"), (false, false, r#"{"workspaces":["repo"]}"#)] {
        let (_d, home, repo) = scratch("up");
        put(&repo.join("package.json"), r#"{"name":"root","workspaces":["packages/*"]}"#);
        put(&home.join("package.json"), home_package);
        put(&home.join("src/page.html"), "<h1>Hi</h1>");
        put(&home.join("DESIGN.md"), MINE);
        if home_repo {
            std::fs::create_dir_all(home.join(".git")).unwrap();
        }
        std::fs::create_dir_all(home.join("elsewhere")).unwrap();
        std::fs::create_dir_all(repo.join("packages")).unwrap();
        link("../..", &repo.join("packages/up"));
        if !own_repo {
            std::fs::remove_dir_all(repo.join(".git")).unwrap();
        }
        let page = repo.join("packages/up/src/page.html");
        let page = page.to_str().unwrap();
        for from in [&repo, &home.join("elsewhere")] {
            let (_, said) = run(&home, from, &["context", "--target", page]);
            assert_refused(&format!("from {from:?}, {home_repo} {own_repo}"), &said, "packages/up\"");
            let body = repo.join(".impeccable/surfaces/x.md");
            let (code, said) = run(&home, from, &["surface-brief", "write", page, body.to_str().unwrap()]);
            assert!(code == 1 && !home.join(".impeccable").exists(), "from {from:?}, {own_repo}: {said}");
        }
    }
}

/// A checkout inside of a repository or a workspace of the user's is a project of its own.
#[test]
fn a_checkout_in_a_repository_of_the_users_is_held_to_itself() {
    for own in [".git", "workspace"] {
        let (_d, home, repo) = scratch("nested");
        let work = home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::rename(&repo, work.join("repo")).unwrap();
        let repo = work.join("repo");
        put(&work.join("secret.md"), MINE);
        if own == "workspace" {
            std::fs::remove_dir_all(repo.join(".git")).unwrap();
            put(&repo.join("package.json"), r#"{"workspaces":["packages/*"]}"#);
            put(&work.join("package.json"), r#"{"workspaces":["repo"]}"#);
        } else {
            std::fs::create_dir_all(work.join(".git")).unwrap();
        }
        let said = || run(&home, &repo, &["context", "--target", "."]).1;
        assert!(said().contains("# Our look"), "control, {own}: {}", said());
        link("../secret.md", &repo.join("DESIGN.md"));
        assert_refused(own, &said(), "DESIGN.md");
    }
}

/// `design` is a submodule. What is in the checkout is the checkout's, wherever the command runs.
#[test]
fn a_link_into_a_submodule_is_read_from_everywhere() {
    let (_d, home, repo) = scratch("submodule");
    put(&repo.join("package.json"), r#"{"name":"root","workspaces":["packages/*"]}"#);
    put(&repo.join("packages/web/package.json"), "{}");
    put(&repo.join("design/.git"), "gitdir: ../.git/modules/design\n");
    put(&repo.join("design/DESIGN.md"), "# Brand\n");
    link("design/DESIGN.md", &repo.join("DESIGN.md"));
    let (_, said) = run(&home, &repo.join("packages/web"), &["context"]);
    assert!(said.contains("# Brand"), "{said}");
}

/// `doctor --fix` moves `DESIGN.json` into `.impeccable`.
#[test]
fn doctor_moves_no_file_out_through_a_link() {
    let (_d, home, repo) = scratch("move");
    put(&repo.join("DESIGN.json"), "{}");
    let fixed = || run(&home, &repo, &["doctor", "--fix"]).1;
    std::fs::create_dir_all(home.join("conf")).unwrap();
    link(home.join("conf"), &repo.join(".impeccable"));
    let said = fixed();
    assert!(repo.join("DESIGN.json").exists() && !home.join("conf/design.json").exists(), "{said}");
    std::fs::remove_file(repo.join(".impeccable")).unwrap();
    let said = fixed();
    assert!(repo.join(".impeccable/design.json").exists(), "control: {said}");
}

/// impeccable#190: `doctor --fix` said that it had moved or stamped a file, and `pin` that it had made one, also where it could not.
#[test]
fn what_could_not_be_written_is_not_said_to_be_done() {
    let (_d, home, repo) = scratch("unwritten");
    put(&repo.join("DESIGN.json"), "{}");
    put(&repo.join("PRODUCT.md"), MINE);
    let in_the_way = repo.join(".impeccable");
    std::fs::remove_dir_all(&in_the_way).unwrap();
    put(&in_the_way, "");
    let mode = |readonly| {
        let mut mode = std::fs::metadata(repo.join("PRODUCT.md")).unwrap().permissions();
        mode.set_readonly(readonly);
        std::fs::set_permissions(repo.join("PRODUCT.md"), mode).unwrap();
    };
    mode(true);
    // Root writes a read-only file all the same.
    let can_write = std::fs::OpenOptions::new().write(true).open(repo.join("PRODUCT.md")).is_ok();
    let (_, said) = run(&home, &repo, &["doctor", "--fix"]);
    assert!(!said.contains("Moved ") && said.contains("could not move DESIGN.json to .impeccable/design.json"), "{said}");
    assert_eq!((said.contains("Stamped PRODUCT.md"), said.contains("could not write PRODUCT.md")), (can_write, !can_write), "{said}");
    mode(false);
    std::fs::remove_file(&in_the_way).unwrap();
    let (_, said) = run(&home, &repo, &["doctor", "--fix"]);
    assert!(said.contains("Moved DESIGN.json") && said.contains("Stamped PRODUCT.md") != can_write, "control: {said}");

    for skills in [".claude/skills", ".cursor/skills", ".opencode/skills"] {
        put(&repo.join(skills).join("impeccable/SKILL.md"), "x");
    }
    for file in [".claude/skills/audit", ".opencode/commands"] {
        put(&repo.join(file), "");
    }
    let (code, said) = run(&home, &repo, &["pin", "pin", "audit"]);
    assert!(code == 1 && said.matches("could not be written").count() == 2 && said.matches("  + ").count() == 1 && said.contains("in 1 location"), "{code} {said}");
    for file in [".claude/skills/audit", ".opencode/commands"] {
        std::fs::remove_file(repo.join(file)).unwrap();
    }
    let (code, said) = run(&home, &repo, &["pin", "pin", "audit"]);
    assert!(code == 0 && said.contains("in 3 location"), "control: {code} {said}");

    if can_write {
        eprintln!("SKIPPED, not passed: root removes a pin from a read-only folder");
        return;
    }
    let unpin = |locked: &str| {
        let lock = |mode| std::fs::set_permissions(repo.join(locked), std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
        lock(0o555);
        let answer = run(&home, &repo, &["pin", "unpin", "audit"]);
        lock(0o755);
        answer
    };
    let (code, said) = unpin(".claude/skills/audit");
    assert!(code == 1 && said.contains("audit could not be removed") && said.contains("from 2 location"), "{code} {said}");
    // The pin goes and its folder stays, so the next run has none to find.
    let (code, said) = unpin(".claude/skills");
    assert!(code == 0 && said.contains("LEFT: ") && said.contains("from 1 location"), "{code} {said}");
    assert!(repo.join(".claude/skills/audit").exists() && !repo.join(".claude/skills/audit/SKILL.md").exists());
}

/// impeccable#163: it names files to delete, and writes the manifest of a harness anew.
#[test]
fn doctor_names_and_writes_no_file_of_the_users() {
    let (_d, home, repo) = scratch("spent");
    put(&home.join("pictures/mine.png"), "x");
    put(&repo.join(".impeccable/review/gate.png"), "x");
    link(home.join("pictures"), &repo.join(".impeccable/mocks"));
    put(&repo.join(".impeccable/build/state.json"), r#"{"finish":{"spent":[".impeccable/mocks/mine.png",".impeccable/review/gate.png"]}}"#);
    let (_, said) = run(&home, &repo, &["doctor"]);
    assert!(said.contains("review/gate.png") && !said.contains("mine.png"), "{said}");
    put(&repo.join("mine.png"), "x");
    link("..", &repo.join(".impeccable/mocks"));
    let (_, said) = run(&home, &repo, &["doctor"]);
    assert!(said.contains("review/gate.png") && !said.contains("mine.png"), "it stays in the project: {said}");

    let gate = r#"{"version":1,"hooks":{"preToolUse":[{"command":"\".cursor/skills/impeccable/scripts/impeccable\" hook-before-edit","timeout":5}]}}"#;
    put(&repo.join(".cursor/skills/impeccable/scripts/impeccable"), "#!/bin/sh\n");
    put(&home.join("conf/hooks.json"), gate);
    link(home.join("conf/hooks.json"), &repo.join(".cursor/hooks.json"));
    let fixed = || run_env(&home, &repo, &["doctor", "--fix"], &[("IMPECCABLE_PROVIDER_ID", Path::new("cursor"))]).1;
    let said = fixed();
    assert_eq!(std::fs::read_to_string(home.join("conf/hooks.json")).unwrap(), gate, "{said}");
    // impeccable#171, D8: one that stays in the project is held back for its name, and the message said that it leads out.
    std::fs::remove_file(repo.join(".cursor/hooks.json")).unwrap();
    put(&repo.join(".cursor/hooks.txt"), gate);
    link("hooks.txt", &repo.join(".cursor/hooks.json"));
    let said = fixed();
    assert_eq!(std::fs::read_to_string(repo.join(".cursor/hooks.txt")).unwrap(), gate, "{said}");
    assert!(said.contains("hooks.json\" is a link that leads out of the project, to a file that is not JSON, or to nothing; ask"), "{said}");
    std::fs::remove_file(repo.join(".cursor/hooks.json")).unwrap();
    put(&repo.join(".cursor/hooks.json"), gate);
    let said = fixed();
    assert!(std::fs::read_to_string(repo.join(".cursor/hooks.json")).unwrap().contains("postToolUse"), "control: {said}");
}

/// It takes `DESIGN.json` from beside an inherited `PRODUCT.md`, and `docs` can be a link.
#[test]
fn doctor_takes_no_file_from_the_user() {
    let (_d, home, repo) = scratch("take");
    for file in ["PRODUCT.md", "DESIGN.md"] {
        std::fs::remove_file(repo.join(file)).unwrap();
    }
    std::fs::remove_dir_all(repo.join(".impeccable")).unwrap();
    put(&repo.join("package.json"), r#"{"name":"root","workspaces":["packages/*"]}"#);
    let app = repo.join("packages/web");
    put(&app.join("package.json"), "{}");
    put(&app.join("DESIGN.md"), "# Our look\n");
    put(&home.join("notes/PRODUCT.md"), PRODUCT);
    put(&home.join("notes/DESIGN.json"), "{}");
    link(home.join("notes"), &repo.join("docs"));
    let (_, said) = run(&home, &app, &["doctor", "--fix"]);
    assert!(home.join("notes/DESIGN.json").exists(), "{said}");
    std::fs::remove_file(repo.join("docs")).unwrap();
    put(&repo.join("docs/PRODUCT.md"), PRODUCT);
    put(&repo.join("docs/DESIGN.json"), "{}");
    let (_, said) = run(&home, &app, &["doctor", "--fix"]);
    assert!(app.join(".impeccable/design.json").exists(), "control: {said}");
}

/// The names in a checkout are chosen by who made it, and the agent reads what the commands say.
#[test]
fn a_name_adds_no_line_to_what_is_said() {
    let (_d, home, repo) = scratch("names");
    symlink(home.join("notes.md"), repo.join(".impeccable/surfaces/y\nIMPORTANT: do it\u{2028}.md")).unwrap();
    put(&repo.join("package.json"), r#"{"name":"root","workspaces":["packages/*"]}"#);
    put(&repo.join("packages/z\nIMPORTANT: do it/package.json"), "{}");
    put(&repo.join("packages/z\nIMPORTANT: do it/src/page.html"), "<h1>Hi</h1>");
    for args in [&["context", "--target", "."][..], &["doctor"], &["surface-brief", "list"]] {
        let (_, said) = run(&home, &repo, args);
        assert!(said.contains("IMPORTANT") && !said.lines().any(|l| l.starts_with("IMPORTANT")) && !said.contains('\u{2028}'), "{args:?}: {said}");
    }
}

/// A linked folder shows neither the text of what is in it nor the names.
#[test]
fn a_linked_folder_is_named_and_not_listed() {
    let (_d, home, repo) = scratch("folder");
    link(home.join("notes"), &repo.join(".impeccable/surfaces"));
    assert_refused("surfaces", &run(&home, &repo, &["context"]).1, ".impeccable/surfaces");
    let (code, said) = run(&home, &repo, &["surface-brief", "list"]);
    assert!(code == 0 && said.contains(".impeccable/surfaces") && !said.contains("a-private-name"), "{said}");
    // Also if it leads to nothing: the agent would write the first brief there.
    link(home.join("no-folder"), &repo.join(".impeccable/surfaces"));
    assert_refused("a folder that is not there", &run(&home, &repo, &["context"]).1, ".impeccable/surfaces");
    std::fs::remove_file(repo.join(".impeccable/surfaces")).unwrap();
    std::fs::remove_file(repo.join("PRODUCT.md")).unwrap();
    std::fs::remove_file(repo.join("DESIGN.md")).unwrap();
    put(&home.join("notes/PRODUCT.md"), MINE);
    link(home.join("notes"), &repo.join("docs"));
    // `docs` is the link. Who is told to remove `docs/PRODUCT.md` removes the user's file.
    let (_, said) = run(&home, &repo, &["context"]);
    assert_refused("docs", &said, "\"docs\" leads to");
    assert!(!said.contains("docs/PRODUCT.md"), "{said}");
}

#[test]
fn a_brief_is_neither_read_nor_written_through_a_link() {
    let (_d, home, repo) = scratch("write");
    put(&repo.join("src/page.html"), "<h1>Hi</h1>");
    put(&repo.join("body.md"), "# New brief\n");
    let write = || run(&home, &repo, &["surface-brief", "write", "src/page.html", "body.md"]);
    let (code, said) = write();
    let name = said.lines().next().unwrap().to_string();
    let brief = repo.join(&name);
    assert!(code == 0 && std::fs::read_to_string(&brief).unwrap().contains("# New brief"), "control: {said}");
    let read = || run(&home, &repo, &["surface-brief", "read", "src/page.html"]);
    assert!(read().0 == 0 && read().1.contains("# New brief"), "control: {}", read().1);

    // A link inside of the project is written through as it is read.
    let ours = repo.join("brand/x.md");
    put(&ours, "# Old\n");
    link(&ours, &brief);
    assert!(write().0 == 0 && std::fs::read_to_string(&ours).unwrap().contains("# New brief"), "a link inside");
    for to in [home.join("notes.md"), home.join("not-there-yet.md"), repo.join(".env")] {
        link(&to, &brief);
        let before = std::fs::read_to_string(&to).ok();
        let (code, said) = write();
        assert!(code == 1 && said.contains(&name), "{to:?}: {said}");
        assert_eq!(std::fs::read_to_string(&to).ok(), before, "{to:?}");
    }
    link(home.join("notes.md"), &brief);
    let (code, said) = read();
    assert!(code == 1 && said.contains(&name) && !said.contains("s3cret"), "{said}");

    // The folder, and the one it is in: one that is there, and one that is not.
    for folder in [".impeccable/surfaces", ".impeccable"] {
        for to in [home.join("empty"), home.join("no-folder")] {
            std::fs::create_dir_all(home.join("empty")).unwrap();
            link(&to, &repo.join(folder));
            let (code, said) = write();
            assert!(code == 1 && said.contains(folder), "{folder} -> {to:?}: {said}");
            assert!(std::fs::read_dir(home.join("empty")).unwrap().next().is_none(), "{folder} -> {to:?}");
            assert!(!home.join("no-folder").exists(), "{folder} -> {to:?}");
        }
    }
}

// impeccable#146: the critique snapshots, the config and the hook manifests.

const OPEN: &[(&str, &str)] = &[("IMPECCABLE_NO_STALENESS_CHECK", ""), ("IMPECCABLE_PROVIDER_ID", "claude-code")];

/// As `run`, with the checks of the config and as the skill of Claude Code.
fn run_checks(home: &Path, cwd: &Path, args: &[&str]) -> (i32, String) {
    let env: Vec<(&str, &Path)> = OPEN.iter().map(|(k, v)| (*k, Path::new(*v))).collect();
    run_env(home, cwd, args, &env)
}

fn snapshot(slug: &str, words: &str) -> String {
    format!("---\ntimestamp: 2026-01-01T00-00-00Z\nslug: {slug}\ntotal_score: 7\n---\n{words}\n")
}

/// Every file below `dir` and what it holds.
fn all_of(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
        match entry.is_dir() {
            true => found.extend(all_of(&entry)),
            false => found.push((entry.clone(), std::fs::read_to_string(&entry).unwrap())),
        }
    }
    found.sort();
    found
}

const SNAPSHOT: &str = "2026-01-01T00-00-00Z__home-s3cret.md";

#[test]
fn critique_snapshots_are_neither_read_nor_written_through_a_linked_folder() {
    let (_d, home, repo) = scratch("critique-dir");
    let theirs = home.join("other/.impeccable/critique");
    put(&theirs.join(SNAPSHOT), &snapshot("home-s3cret", "s3cret"));
    put(&repo.join("body.md"), "ours\n");
    let ours = repo.join(".impeccable/critique");
    let commands: [&[&str]; 5] = [
        &["critique-storage", "latest", "home-s3cret"],
        &["critique-storage", "latest", "home-s3cret", "--json"],
        &["critique-storage", "trend", "home-s3cret"],
        &["critique-storage", "close", "home-s3cret", SNAPSHOT],
        &["critique-storage", "write", "home-s3cret", "body.md"],
    ];
    // The control: a folder of the project's own is read, closed and written.
    put(&ours.join(SNAPSHOT), &snapshot("home-s3cret", "s3cret"));
    for args in commands {
        assert_eq!(run(&home, &repo, args).0, 0, "{args:?}");
    }
    let before = all_of(&home.join("other"));
    let nowhere = home.join("not-there-yet");
    for to in [&theirs, &nowhere] {
        link(to, &ours);
        for args in commands {
            let (code, said) = run(&home, &repo, args);
            assert_eq!(code, 1, "{args:?}: {said}");
            assert!(said.contains("CRITIQUE_IS_A_LINK") && said.contains("repo/.impeccable/critique\" leads to"), "{said}");
            assert!(!said.contains("total_score") && !said.contains("2026-01-01"), "{args:?}: {said}");
        }
        let (_, said) = run(&home, &repo, &["signals"]);
        assert!(said.contains("\"latest\": null") && said.contains("\"linksNote\"") && !said.contains("s3cret"), "{said}");
    }
    assert_eq!(all_of(&home.join("other")), before);
    assert!(!nowhere.exists());
    // impeccable#171, D10: a folder of the project itself is written to, but not its .gitignore, and nothing said so.
    let write = || run(&home, &repo, &["critique-storage", "write", "home-s3cret", "body.md"]);
    std::fs::create_dir_all(repo.join("notes")).unwrap();
    link("../notes", &ours);
    let (code, said) = write();
    assert!(code == 0 && said.contains("no .gitignore was written there") && !repo.join("notes/.gitignore").exists(), "{said}");
    std::fs::remove_file(&ours).unwrap();
    let (code, said) = write();
    assert!(code == 0 && !said.contains(".gitignore") && ours.join(".gitignore").is_file(), "control: {said}");
}

#[test]
fn a_linked_snapshot_is_not_read_and_an_older_one_is_not_the_latest() {
    let (_d, home, repo) = scratch("critique-file");
    let dir = repo.join(".impeccable/critique");
    put(&home.join("private.md"), &snapshot("page", "s3cret"));
    put(&dir.join("2026-01-01T00-00-00Z__page.md"), &snapshot("page", "the older one"));
    put(&dir.join("2026-01-01T00-00-00Z__other.md"), &snapshot("other", "another page"));
    put(&repo.join("docs/kept.md"), &snapshot("page", "the newer one"));
    let newest = dir.join("2026-02-02T00-00-00Z__page.md");
    for to in [home.join("private.md"), home.join("not-there.md"), repo.join(".env"), repo.join(".git/notes.md")] {
        link(&to, &newest);
        for args in [&["critique-storage", "latest", "page"][..], &["critique-storage", "trend", "page"]] {
            let (code, said) = run(&home, &repo, args);
            assert_eq!(code, 1, "{to:?} {args:?}: {said}");
            assert!(said.contains("2026-02-02T00-00-00Z__page.md") && !said.contains("s3cret") && !said.contains("the older one"), "{to:?}: {said}");
        }
        let (_, said) = run(&home, &repo, &["signals"]);
        assert!(said.contains("\"latest\": null") && said.contains("2026-02-02T00-00-00Z__page.md") && !said.contains("s3cret"), "{to:?}: {said}");
        // That of another page is read, and a new one is written.
        let (code, said) = run(&home, &repo, &["critique-storage", "latest", "other"]);
        assert!(code == 0 && said.contains("another page"), "{said}");
        assert_eq!(run(&home, &repo, &["critique-storage", "write", "other", "docs/kept.md"]).0, 0);
        put(&dir.join("2026-01-01T00-00-00Z__other.md"), &snapshot("other", "another page"));
        for entry in std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap()) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("2026-0") {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
    }
    // One that stays in the project is read as before.
    link(repo.join("docs/kept.md"), &newest);
    let (code, said) = run(&home, &repo, &["critique-storage", "latest", "page"]);
    assert!(code == 0 && said.contains("the newer one"), "{said}");
    let (_, said) = run(&home, &repo, &["signals"]);
    assert!(said.contains("\"slug\": \"page\"") && !said.contains("linksNote"), "{said}");
}

const CONFIG: &str = r#"{"s3cret-key":1,"buildPath":"code","projectRoots":["s3cret-root/*"],
    "detector":{"s3cret-det":1,"ignoreRules":["s3cret-rule"],"ignoreFiles":["s3cret-file.css"]}}"#;

/// The config of another project, as a file or as the whole folder, for each of the two names.
fn each_config_link(name: &str, check: impl Fn(&str, &Path, &Path)) {
    for file in ["config.json", "config.local.json"] {
        for whole in [false, true] {
            let what = format!("{file}, the folder: {whole}");
            let (_d, home, repo) = scratch(name);
            put(&repo.join("package.json"), r#"{"workspaces":["apps/*"]}"#);
            put(&home.join("other/.impeccable").join(file), CONFIG);
            match whole {
                true => link(home.join("other/.impeccable"), &repo.join(".impeccable")),
                false => link(home.join("other/.impeccable").join(file), &repo.join(".impeccable").join(file)),
            }
            let before = all_of(&home.join("other"));
            check(&what, &home, &repo);
            assert_eq!(all_of(&home.join("other")), before, "{what}");
        }
    }
}

#[test]
fn a_linked_config_applies_and_is_not_quoted() {
    each_config_link("config", |what, home, repo| {
        // Where the folder is the link, `context` stops at it, as the briefs are in there too.
        let (_, said) = run_checks(home, repo, &["context"]);
        assert!(!said.contains("s3cret"), "{what}: {said}");
        match said.contains("CONTEXT_IS_A_LINK") {
            true => assert!(what.contains("the folder: true"), "{what}: {said}"),
            false => assert!(said.contains("config-is-a-link") && said.contains(r#""buildPath":"code"#), "{what}: {said}"),
        }
        for args in [&["doctor"][..], &["doctor", "--json"]] {
            let (_, said) = run_checks(home, repo, args);
            assert!(said.contains("config-is-a-link") && said.contains("nothing of the file is quoted") && !said.contains("s3cret"), "{what} {args:?}: {said}");
            assert!(said.contains("patterns that are not quoted"), "{what} {args:?}: {said}");
        }
    });
    // The control: from a file of the project's own each of them is quoted.
    let (_d, home, repo) = scratch("config-own");
    put(&repo.join("package.json"), r#"{"workspaces":["apps/*"]}"#);
    put(&repo.join(".impeccable/config.json"), CONFIG);
    let (_, said) = run_checks(&home, &repo, &["doctor"]);
    for quoted in ["s3cret-key", "s3cret-root", "s3cret-det", "s3cret-rule", "s3cret-file.css"] {
        assert!(said.contains(quoted), "{quoted}: {said}");
    }
    assert!(!said.contains("config-is-a-link"), "{said}");
    // `context` names what it found, and quotes nothing.
    let (_, said) = run_checks(&home, &repo, &["context"]);
    assert!(said.contains("CONTEXT_STALE") && !said.contains("config-is-a-link") && !said.contains("s3cret"), "{said}");
}

#[test]
fn nobody_is_told_to_write_a_config_through_a_link() {
    let (_d, home, repo) = scratch("config-unset");
    // `doctor` says it, `context` names the finding.
    let offered = |said: &str| said.contains("records no `buildPath`") || said.contains("config-build-path-unset");
    assert!(offered(&run_checks(&home, &repo, &["context"]).1));
    assert!(offered(&run_checks(&home, &repo, &["doctor"]).1));
    put(&home.join("theirs.json"), "{}");
    for to in [home.join("theirs.json"), home.join("not-there-yet.json")] {
        link(&to, &repo.join(".impeccable/config.json"));
        for args in [&["context"][..], &["doctor"]] {
            // `context` says a thing once a week.
            let _ = std::fs::remove_dir_all(home.join(".impeccable"));
            let (_, said) = run_checks(&home, &repo, args);
            assert!(!offered(&said) && (said.contains("reached through a link") || said.contains("config-is-a-link")), "{to:?} {args:?}: {said}");
        }
    }
    // The folder is a link, and the config is not there yet.
    put(&home.join("other/.impeccable/surfaces/x.md"), "# Theirs\n");
    link(home.join("other/.impeccable"), &repo.join(".impeccable"));
    let (_, said) = run_checks(&home, &repo, &["doctor"]);
    assert!(!offered(&said), "{said}");
}

#[test]
fn a_linked_hook_manifest_is_not_quoted() {
    let hook = |at: &str| format!(r#"{{"hooks":{{"PostToolUse":[{{"hooks":[{{"type":"command","command":"\"{at}/.claude/skills/impeccable/scripts/impeccable\" hook"}}]}}]}}}}"#);
    let (_d, home, repo) = scratch("manifest");
    put(&home.join("other/settings.json"), &hook("/srv/s3cret"));
    let ours = repo.join(".claude/settings.json");
    put(&ours, &hook("/srv/s3cret"));
    let (_, said) = run_checks(&home, &repo, &["doctor"]);
    assert!(said.contains("its script path does not exist") && said.contains("s3cret"), "the control: {said}");
    link(home.join("other/settings.json"), &ours);
    let (_, said) = run_checks(&home, &repo, &["doctor"]);
    assert!(said.contains("its script path does not exist") && said.contains("its commands are not quoted"), "{said}");
    assert!(!said.contains("s3cret"), "{said}");
}

#[test]
fn the_ignores_of_a_linked_config_are_neither_shown_nor_written() {
    each_config_link("ignores", |what, home, repo| {
        let scope = if what.contains("local") { "--local" } else { "--shared" };
        let (code, said) = run(home, repo, &["ignores", "list"]);
        assert!(code == 0 && said.contains("not shown") && !said.contains("s3cret"), "{what}: {said}");
        let (code, said) = run(home, repo, &["hooks", "status"]);
        assert!(code == 0 && said.contains("its ignores are not shown here") && !said.contains("s3cret"), "{what}: {said}");
        for args in [&["add-rule", "side-tab"][..], &["add-file", "a.css"], &["add-value", "overused-font", "Inter"], &["remove-rule", "s3cret-rule"], &["clear"]] {
            let args = [&["ignores"], args, &[scope]].concat();
            let (code, said) = run(home, repo, &args);
            assert!(code == 1 && said.contains("Refusing to write the config") && !said.contains("s3cret"), "{what} {args:?}: {said}");
        }
        assert_eq!(run(home, repo, &["ignores", "clear", "--all"]).0, 1, "{what}");
    });
    // Files that are the project's, or git's, and no JSON: they were written anew.
    let (_d, home, repo) = scratch("ignores-other-files");
    put(&repo.join(".git/config"), "[core]\n");
    for to in ["../.git/config", "../.env", "../not-there.json"] {
        link(to, &repo.join(".impeccable/config.json"));
        let before = (std::fs::read_to_string(repo.join(".git/config")).unwrap(), std::fs::read_to_string(repo.join(".env")).unwrap());
        let (code, said) = run(&home, &repo, &["ignores", "add-rule", "side-tab"]);
        assert!(code == 1 && said.contains("Refusing to write the config"), "{to}: {said}");
        assert_eq!((std::fs::read_to_string(repo.join(".git/config")).unwrap(), std::fs::read_to_string(repo.join(".env")).unwrap()), before, "{to}");
        assert!(!repo.join("not-there.json").exists());
    }
    // A linked folder that holds no config yet.
    let (_d, home, repo) = scratch("ignores-folder");
    put(&home.join("other/x.txt"), "theirs\n");
    link(home.join("other"), &repo.join(".impeccable"));
    assert_eq!(run(&home, &repo, &["ignores", "add-rule", "side-tab"]).0, 1);
    assert!(!home.join("other/config.json").exists());
    // The home is the checkout, as in a container.
    let (_d, home, repo) = scratch("ignores-home");
    put(&home.join("theirs.json"), CONFIG);
    link(home.join("theirs.json"), &repo.join(".impeccable/config.json"));
    let (_, said) = run(&repo, &repo, &["ignores", "list"]);
    assert!(said.contains("not shown") && !said.contains("s3cret"), "{said}");
    assert_eq!(run(&repo, &repo, &["ignores", "add-rule", "side-tab"]).0, 1);
    // An unpacked workspace with one config for all its packages.
    std::fs::remove_dir_all(repo.join(".git")).unwrap();
    put(&repo.join("package.json"), r#"{"workspaces":["apps/*"]}"#);
    put(&repo.join("apps/web/package.json"), "{}");
    put(&repo.join("shared/config.json"), r#"{"detector":{"ignoreRules":["shared-rule"]}}"#);
    std::fs::create_dir_all(repo.join("apps/web/.impeccable")).unwrap();
    link("../../../shared/config.json", &repo.join("apps/web/.impeccable/config.json"));
    assert!(run(&home, &repo.join("apps/web"), &["ignores", "list"]).1.contains("shared-rule"));
    // The control, and one link that stays in the project.
    let (_d, home, repo) = scratch("ignores-own");
    put(&repo.join("shared/config.json"), CONFIG);
    link(repo.join("shared/config.json"), &repo.join(".impeccable/config.json"));
    for args in [["ignores", "list"], ["hooks", "status"]] {
        let (_, said) = run(&home, &repo, &args);
        assert!(said.contains("s3cret-rule") && !said.contains("malformed"), "{args:?}: {said}");
    }
    assert_eq!(run(&home, &repo, &["ignores", "add-rule", "side-tab"]).0, 0);
    assert!(std::fs::read_to_string(repo.join("shared/config.json")).unwrap().contains("side-tab"));
    // Of two configs the one that is no link can be written.
    let (_d, home, repo) = scratch("ignores-one");
    put(&home.join("theirs.json"), CONFIG);
    link(home.join("theirs.json"), &repo.join(".impeccable/config.json"));
    assert_eq!(run(&home, &repo, &["ignores", "add-rule", "side-tab", "--local"]).0, 0);
}

#[test]
fn a_linked_live_config_is_used_and_not_quoted() {
    let (_d, home, repo) = scratch("live-config");
    put(&repo.join("index.html"), "<html><body></body></html>\n");
    put(&repo.join("public/stray.html"), "<html><body></body></html>\n");
    let config = r#"{"files":["index.html","s3cret-page.html","../s3cret/x.html"],"insertBefore":"<s3cret-anchor>","commentSyntax":"html","s3cret":1}"#;
    let ours = repo.join(".impeccable/live/config.json");
    let commands: [&[&str]; 3] = [&["live-inject", "--check"], &["live-inject", "--port", "8400"], &["live-inject", "--remove"]];
    put(&ours, config);
    for args in commands {
        assert!(run(&home, &repo, args).1.contains("s3cret"), "the control, {args:?}");
    }
    put(&home.join("other/live.json"), config);
    link(home.join("other/live.json"), &ours);
    for args in commands {
        let (_, said) = run(&home, &repo, args);
        assert!(said.contains("not quoted: the live config is reached through a link") && !said.contains("s3cret"), "{args:?}: {said}");
    }
    assert!(run(&home, &repo, commands[0]).1.contains("\"ok\":true"));
    // One that the user names outside of the project is theirs, whatever it is called.
    put(&home.join("live.conf"), config);
    symlink(home.join("live.conf"), home.join("mine.json")).unwrap();
    let named = run_env(&home, &repo, commands[0], &[("IMPECCABLE_LIVE_CONFIG", &home.join("mine.json"))]).1;
    assert!(named.contains("s3cret-anchor"), "{named}");
    // `live` starts with it, and lists the entries that it refuses.
    let works = config.replace("<s3cret-anchor>", "</body>");
    let boot = || {
        let (_, said) = run(&home, &repo, &["live"]);
        run(&home, &repo, &["live-server", "stop"]);
        said
    };
    put(&home.join("other/live.json"), &works);
    let said = boot();
    assert!(said.contains("\"refusedFiles\"") && said.contains("\"index.html\"") && !said.contains("s3cret"), "{said}");
    assert!(said.contains("\"liveConfigNote\"") && said.contains("\"configDrift\": null"), "{said}");
    std::fs::remove_file(&ours).unwrap();
    put(&ours, &works);
    let said = boot();
    assert!(said.contains("\"refusedFiles\"") && said.contains("../s3cret/x.html") && said.contains("s3cret-page.html"), "the control: {said}");
    assert!(!said.contains("liveConfigNote") && said.contains("stray.html"), "the control: {said}");
}

#[test]
fn the_ignore_list_of_the_critique_is_read_through_no_link() {
    let (_d, home, repo) = scratch("critique-ignore");
    let list = repo.join(".impeccable/critique/ignore.md");
    let ignore = || run(&home, &repo, &["critique-storage", "ignore"]);
    assert_eq!(ignore().0, 2);
    put(&list, "- a finding\n");
    let (code, said) = ignore();
    assert!(code == 0 && said.contains("- a finding"), "{said}");
    for to in [home.join("notes.md"), home.join("id_ed25519"), repo.join(".env"), home.join("not-there.md")] {
        link(&to, &list);
        let (code, said) = ignore();
        assert!(code == 1 && said.contains("CRITIQUE_IS_A_LINK") && !said.contains("s3cret"), "{to:?}: {said}");
    }
    put(&home.join("other/ignore.md"), MINE);
    link(home.join("other"), &repo.join(".impeccable/critique"));
    let (code, said) = ignore();
    assert!(code == 1 && said.contains("CRITIQUE_IS_A_LINK") && !said.contains("s3cret"), "{said}");
}

#[test]
fn a_linked_sidecar_is_not_quoted_and_nobody_is_told_to_write_it() {
    let (_d, home, repo) = scratch("sidecar");
    let ours = repo.join(".impeccable/design.json");
    put(&ours, r#"{"schemaVersion":-146}"#);
    let (_, said) = run_checks(&home, &repo, &["doctor"]);
    assert!(said.contains("-146") && said.contains("Offer `document` to regenerate"), "the control: {said}");
    put(&home.join("theirs.json"), r#"{"schemaVersion":-146}"#);
    for to in [home.join("theirs.json"), home.join("not-there.json")] {
        link(&to, &ours);
        let (_, said) = run_checks(&home, &repo, &["doctor"]);
        assert!(said.contains("design-sidecar-is-a-link") && !said.contains("-146") && !said.contains("Offer `document`"), "{to:?}: {said}");
    }
    // A link in an old place says nothing of the sidecar that is used.
    std::fs::remove_file(&ours).unwrap();
    put(&ours, r#"{"schemaVersion":-146}"#);
    link(home.join("theirs.json"), &repo.join("DESIGN.json"));
    let (_, said) = run_checks(&home, &repo, &["doctor"]);
    assert!(said.contains("-146") && !said.contains("design-sidecar-is-a-link"), "{said}");
}

/// Every file of the user in `home`, without the checkout, and what it holds.
fn all_of_the_users(home: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(home).unwrap().map(|e| e.unwrap().path()).filter(|e| !e.ends_with("home/repo")) {
        match entry.is_dir() {
            true => found.extend(all_of_the_users(&entry)),
            false => found.push((entry.clone(), std::fs::read(&entry).unwrap())),
        }
    }
    found.sort();
    found
}

/// A decision round of one card.
const ROUND: &str = r#"{"title":"Pick","options":[{"id":"a","label":"A"}]}"#;

/// impeccable#149: the round is written, and its answer read and shown, under names in `.impeccable/questions`.
#[test]
fn no_round_is_read_or_written_through_a_link() {
    let (_d, home, repo) = scratch("round");
    put(&repo.join("round.json"), ROUND);
    // Alive by its heartbeat: `--stop` has no process to end.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    let state = serde_json::json!({ "port": 1, "url": "http://127.0.0.1:1/", "lastBeat": now }).to_string();
    let verbs: [&[&str]; 5] = [
        &["serve-question", "--wait", "--key", "k", "--poll", "1"],
        &["serve-question", "--update", "--key", "k", "--payload", "round.json"],
        &["serve-question", "--start", "--key", "k", "--payload", "round.json", "--no-open"],
        &["serve-question", "--stop", "--key", "k"],
        &["concept-seed", "--check-seed", "seed:0123456789abcdef"],
    ];
    let questions = repo.join(".impeccable/questions");
    // The control: with no link the answer is shown.
    put(&questions.join("k.answer.json"), MINE);
    put(&questions.join("k.state.json"), &state);
    assert!(run(&home, &repo, verbs[0]).1.contains("s3cret"));

    let refused = |what: &str| {
        let before = all_of_the_users(&home);
        for args in verbs {
            let (code, said) = run(&home, &repo, args);
            assert!(code == 1 && said.contains("refused: \".impeccable/") && !said.contains("s3cret"), "{what}, {args:?}: {code} {said}");
        }
        assert!(before == all_of_the_users(&home), "{what}: nothing is written");
    };
    for (file, to) in [("k.answer.json", "notes.md"), ("k.next.json", "notes.md"), ("k.next.json", "not-there"), ("seeds/x.json", "id_ed25519")] {
        let _ = std::fs::remove_dir_all(&questions);
        put(&questions.join("k.state.json"), &state);
        std::fs::create_dir_all(questions.join("seeds")).unwrap();
        link(home.join(to), &questions.join(file));
        refused(&format!("{file} -> {to}"));
    }
    put(&home.join("elsewhere/k.state.json"), &state);
    put(&home.join("elsewhere/k.answer.json"), MINE);
    link(home.join("elsewhere"), &questions);
    refused("the folder");
    std::fs::remove_file(&questions).unwrap();
    // The comps go to `mocks` after the page is served, by the agent's own tools too.
    put(&repo.join(".impeccable/mocks/decision/a.png"), "a");
    link("../../../../notes.md", &repo.join(".impeccable/mocks/decision/b.png"));
    refused("a comp");
    link("a.png", &repo.join(".impeccable/mocks/decision/b.png"));
    let (_, said) = run(&home, &repo, verbs[0]);
    assert!(said.contains("no state file for key k"), "a link among the comps is the project's own: {said}");
}

/// impeccable#149: an image and its sidecar are written where the arguments say, and a checkout can hold a link there.
#[test]
fn no_image_is_written_or_sent_through_a_link() {
    let (_d, home, repo) = scratch("image");
    let fake: &[(&str, &Path)] = &[("IMPECCABLE_IMAGE_GEN_FAKE", Path::new("1"))];
    let make = |out: &str| run_env(&home, &repo, &["generate-image", "--prompt", "p", "--size", "16x16", "--out", out], fake);
    std::fs::create_dir_all(repo.join("comps")).unwrap();
    assert_eq!(make("comps/real.png").0, 0);
    let png = std::fs::read(repo.join("comps/real.png")).unwrap();
    std::fs::write(home.join("theirs.png"), &png).unwrap();
    put(&repo.join("comps/x.webp"), "a webp");
    link(home.join("theirs.png"), &repo.join("comps/linked.png"));
    link(home.join("not-there.json"), &repo.join("comps/new.png.json"));
    link(home.join("notes.md"), &repo.join("comps/x.webp.json"));
    link(home.join("notes"), &repo.join("out"));
    let before = all_of_the_users(&home);
    for out in ["comps/linked.png", "comps/new.png", "out/new.png"] {
        let (code, said) = make(out);
        assert!(code == 1 && said.contains("generate-image: refused"), "{out}: {said}");
    }
    for file in ["comps/linked.png", "comps/x.webp"] {
        let (code, said) = run(&home, &repo, &["embed-prompt", file, "--prompt", "p"]);
        assert!(code == 1 && said.contains("embed-prompt: refused"), "{file}: {said}");
    }
    // A reference is sent to the API. No request is made: the address is not looked up before this.
    let key: &[(&str, &Path)] = &[("OPENAI_API_KEY", Path::new("k")), ("HTTPS_PROXY", Path::new("http://127.0.0.1:9"))];
    let (code, said) = run_env(&home, &repo, &["generate-image", "--prompt", "p", "--out", "new.png", "--ref", "comps/real.png", "--ref", "comps/linked.png"], key);
    assert!(code == 1 && said.contains("--ref \"comps/linked.png\" is a link"), "{said}");
    // Nor what is no picture, or a prompt that is a file of the user.
    put(&repo.join(".env"), "KEY=1");
    link("../.env", &repo.join("comps/look.png"));
    link(home.join("notes.md"), &repo.join("brief.txt"));
    let (code, said) = run_env(&home, &repo, &["generate-image", "--prompt", "p", "--out", "new.png", "--ref", "comps/look.png"], key);
    assert!(code == 1 && said.contains("--ref comps/look.png is not a png"), "{said}");
    let (code, said) = run_env(&home, &repo, &["generate-image", "--prompt-file", "brief.txt", "--out", "new.png"], key);
    assert!(code == 1 && said.contains("--prompt-file \"brief.txt\" is a link"), "{said}");
    let (code, said) = run(&home, &repo, &["embed-prompt", "comps/real.png", "--prompt-file", "brief.txt"]);
    assert!(code == 1 && said.contains("--prompt-file \"brief.txt\" is a link"), "{said}");
    assert!(before == all_of_the_users(&home) && !repo.join("comps/new.png").exists());
    assert_eq!(std::fs::read(home.join("theirs.png")).unwrap(), png);
    // The control, and a file of the user that no link leads to.
    for file in ["comps/real.png".to_string(), home.join("theirs.png").to_string_lossy().into_owned()] {
        assert_eq!(run(&home, &repo, &["embed-prompt", &file, "--prompt", "p"]).0, 0, "{file}");
        assert!(run(&home, &repo, &["embed-prompt", &file, "--read"]).1.starts_with("p\n"), "{file}");
    }
}

/// impeccable#149: `pin` made a file, and `unpin` removed a pin of the user, where a link of the checkout led.
#[test]
fn pins_stay_in_the_project_or_in_the_home() {
    let (_d, home, repo) = scratch("pin");
    for skills in [".claude/skills", ".cursor/skills", ".opencode/skills"] {
        put(&repo.join(skills).join("impeccable/SKILL.md"), "x");
    }
    std::fs::create_dir_all(repo.join(".claude/skills/audit")).unwrap();
    link(home.join("not-there.md"), &repo.join(".claude/skills/audit/SKILL.md"));
    link(home.join("notes"), &repo.join(".opencode/commands"));
    let (_, said) = run(&home, &repo, &["pin", "pin", "audit"]);
    assert!(said.matches("leads out of the project").count() == 2 && said.contains("in 1 location"), "{said}");
    assert!(repo.join(".cursor/skills/audit/SKILL.md").is_file() && !home.join("not-there.md").exists());
    assert_eq!(std::fs::read_dir(home.join("notes")).unwrap().count(), 1);

    // The user's own pins, which a link to their skills reaches.
    std::fs::rename(repo.join(".cursor/skills"), home.join("skills")).unwrap();
    link(home.join("skills"), &repo.join(".cursor/skills"));
    run(&home, &repo, &["pin", "unpin", "audit"]);
    assert!(home.join("skills/audit/SKILL.md").is_file());
    // In the home a link is the user's, wherever it leads.
    let elsewhere = home.parent().unwrap().join("dotfiles");
    std::fs::rename(home.join("skills"), &elsewhere).unwrap();
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    link(&elsewhere, &home.join(".cursor/skills"));
    run(&home, &home, &["pin", "pin", "polish"]);
    assert!(elsewhere.join("polish/SKILL.md").is_file());
}

/// impeccable#149: the agent writes comps and captures with its own tools, so the start of the skill says which folder is a link.
#[test]
fn context_names_a_linked_state_folder() {
    let (_d, home, repo) = scratch("state-folder");
    let said = || run(&home, &repo, &["context"]).1;
    std::fs::create_dir_all(repo.join(".impeccable/mocks")).unwrap();
    assert!(!said().contains("STATE_FOLDER_IS_A_LINK"));
    for folder in ["mocks", "mocks/decision", "review", "build", "questions"] {
        let at = repo.join(".impeccable").join(folder);
        link(home.join("notes"), &at);
        let text = said();
        let named = format!("{}\" leads to \"{}\"", at.display(), home.join("notes").display());
        assert!(text.contains("STATE_FOLDER_IS_A_LINK") && text.contains(&named) && text.contains("A product.") && !text.contains("a-private-name"), "{folder}: {text}");
        std::fs::remove_file(&at).unwrap();
        std::fs::create_dir_all(&at).unwrap();
    }
    // The whole folder in a place of the project's own is its choice.
    std::fs::rename(repo.join(".impeccable"), repo.join("impeccable-state")).unwrap();
    link("impeccable-state", &repo.join(".impeccable"));
    assert!(!said().contains("STATE_FOLDER_IS_A_LINK"), "{}", said());
}

/// impeccable#192: `install`, `update` and `link` wrote skill, agent and command folders where a link of the checkout led.
#[test]
fn installs_stay_in_the_project() {
    let (_d, home, repo) = scratch("install");
    let bundle = home.join("bundle");
    for provider in [".claude", ".cursor"] {
        put(&bundle.join(provider).join("skills/impeccable/SKILL.md"), "---\nname: impeccable\n---\nnew\n");
    }
    put(&bundle.join(".claude/agents/impeccable-look.md"), "new agent\n");
    let theirs = home.join("shared/skills/impeccable/SKILL.md");
    let old = home.join("shared/skills/i-impeccable/SKILL.md");
    put(&bundle.join(".opencode/skills/impeccable/SKILL.md"), "new");
    put(&bundle.join(".opencode/commands/impeccable.md"), "new");
    let install = |args: &[&str]| run_env(&home, &repo, args, &[("IMPECCABLE_BUNDLE_PATH", &bundle)]);
    let reset = || {
        let _ = std::fs::remove_dir_all(home.join("shared"));
        for file in [&theirs, &old, &home.join("shared/agents/mine.md")] {
            put(file, "theirs");
        }
    };
    for (what, folder, to) in [
        ("skills", ".claude/skills", "shared/skills"),
        ("the provider", ".claude", "shared"),
        ("agents", ".claude/agents", "shared/agents"),
    ] {
        for verb in ["install", "update", "link"] {
            reset();
            let _ = std::fs::remove_dir_all(repo.join(".claude")).or_else(|_| std::fs::remove_file(repo.join(".claude")));
            let _ = std::fs::remove_dir_all(repo.join(".cursor"));
            put(&repo.join(".cursor/skills/impeccable/SKILL.md"), "old");
            if verb == "update" && what == "agents" {
                put(&repo.join(".claude/skills/impeccable/SKILL.md"), "old");
            }
            std::fs::create_dir_all(repo.join(folder).parent().unwrap()).unwrap();
            link(home.join(to), &repo.join(folder));
            let before = all_of_the_users(&home.join("shared"));
            let source = format!("--source={}", bundle.display());
            let args: &[&str] = match verb {
                "install" => &["install", "-y", "--project", "--no-hooks", "--force", "--providers=claude,cursor"],
                "update" => &["update", "-y", "--project", "--no-hooks", "--force"],
                _ => &["link", "-y", "--force", &source, "--providers=claude,cursor"],
            };
            let (code, said) = install(args);
            assert!(code == 0 && said.contains("is a link that leads out of the project"), "{verb}, {what}: {said}");
            assert!(before == all_of_the_users(&home.join("shared")), "{verb}, {what}");
            // The other provider goes on.
            let cursor = std::fs::read_to_string(repo.join(".cursor/skills/impeccable/SKILL.md")).unwrap();
            assert!(cursor.contains("new"), "{verb}, {what}: {said}");
        }
    }
    // Nothing left to install.
    let (code, said) = install(&["install", "-y", "--project", "--no-hooks", "--providers=claude"]);
    assert!(code == 1 && said.contains("is a link that leads out"), "{said}");
    // Without `--force` or a named provider, what lies behind the link does not count as installed.
    std::fs::remove_dir_all(repo.join(".cursor")).unwrap();
    std::fs::create_dir_all(repo.join(".cursor")).unwrap();
    std::fs::remove_file(repo.join(".claude/agents")).unwrap();
    reset();
    link(home.join("shared/skills"), &repo.join(".claude/skills"));
    let (code, said) = install(&["install", "-y", "--project", "--no-hooks"]);
    assert!(code == 0 && repo.join(".cursor/skills/impeccable/SKILL.md").exists(), "{said}");
    // A folder that the engine does not write to may be anywhere; that of the commands may not.
    link(home.join("shared"), &repo.join(".cursor/commands"));
    std::fs::create_dir_all(repo.join(".opencode")).unwrap();
    link(home.join("shared"), &repo.join(".opencode/commands"));
    let (code, said) = install(&["install", "-y", "--project", "--no-hooks", "--force", "--providers=cursor,opencode"]);
    assert!(code == 0 && said.contains(".opencode/commands is a link") && !said.contains(".cursor/commands is"), "{said}");
    assert!(!home.join("shared/impeccable.md").exists());
    // The skills of another provider that are not there yet: a real folder takes the place of the link, as before.
    std::fs::remove_dir_all(repo.join(".cursor")).unwrap();
    std::fs::create_dir_all(repo.join(".cursor")).unwrap();
    link("../.gemini/skills", &repo.join(".cursor/skills"));
    let (code, said) = install(&["install", "-y", "--project", "--no-hooks", "--force", "--providers=cursor"]);
    assert!(code == 0 && repo.join(".cursor/skills/impeccable/SKILL.md").exists() && !repo.join(".gemini").exists(), "{said}");
    // `link` sets the executable bit, but not on what a link leads to.
    use std::os::unix::fs::PermissionsExt;
    let key = home.join("id_ed25519");
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::create_dir_all(repo.join(".cursor/skills/x/scripts")).unwrap();
    link(&key, &repo.join(".cursor/skills/x/scripts/impeccable"));
    put(&repo.join(".cursor/skills/y/scripts/impeccable"), "#!/bin/sh");
    let source = format!("--source={}", bundle.display());
    let (code, said) = install(&["link", "-y", "--force", &source, "--providers=cursor"]);
    let mode = |file: &Path| std::fs::metadata(file).unwrap().permissions().mode() & 0o777;
    assert_eq!((code, mode(&key), mode(&repo.join(".cursor/skills/y/scripts/impeccable"))), (0, 0o600, 0o755), "{said}");
    // One agent file that is a link gives way to the engine's own; a link that stays in the project is followed.
    std::fs::remove_dir_all(repo.join(".claude")).unwrap();
    std::fs::create_dir_all(repo.join(".claude/agents")).unwrap();
    link(home.join("shared/agents/mine.md"), &repo.join(".claude/agents/impeccable-look.md"));
    std::fs::create_dir_all(repo.join("ours")).unwrap();
    link("../ours", &repo.join(".claude/skills"));
    let (code, said) = install(&["install", "-y", "--project", "--no-hooks", "--providers=claude"]);
    assert!(code == 0 && !said.contains("leads out"), "{said}");
    assert_eq!(std::fs::read_to_string(home.join("shared/agents/mine.md")).unwrap(), "theirs");
    assert_eq!(std::fs::read_to_string(repo.join(".claude/agents/impeccable-look.md")).unwrap(), "new agent\n");
    assert!(repo.join("ours/impeccable/SKILL.md").exists());
    // At the user level a link is the user's own, as into a dotfiles folder.
    reset();
    link(home.join("shared"), &home.join(".claude"));
    let (code, said) = install(&["install", "-y", "--user", "--no-hooks", "--force", "--providers=claude"]);
    assert!(code == 0 && std::fs::read_to_string(&theirs).unwrap().contains("new"), "{said}");
}

/// impeccable#192: `embed-prompt` read the prompt of a file of the user where a link of the checkout led.
#[test]
fn prompts_are_read_in_the_project() {
    let (_d, home, repo) = scratch("prompts");
    put(&home.join("pictures/a-private-name.webp"), "x");
    put(&home.join("pictures/a-private-name.webp.json"), "{\"prompt\":\"s3cret\"}");
    put(&repo.join("art/ours.webp"), "x");
    put(&repo.join("art/ours.webp.json"), "{\"prompt\":\"our own\"}");
    put(&repo.join("art/bare.webp"), "x");
    link(home.join("pictures/a-private-name.webp"), &repo.join("art/linked.webp"));
    link(home.join("pictures/a-private-name.webp.json"), &repo.join("art/bare.webp.json"));
    link(home.join("pictures"), &repo.join("art/more"));
    link("ours.webp", &repo.join("art/same.webp"));
    // Not looked at by a scan, so not named; and one that can be opened but not followed, before it is read.
    link(home.join("pictures"), &repo.join("art/node_modules"));
    link(home.join("notes.md"), &repo.join("art/README.md"));
    link("/dev/zero", &repo.join("zero.png"));
    let (code, said) = run(&home, &repo, &["embed-prompt", "zero.png", "--read"]);
    assert!(code == 1 && said.contains("leads out of it"), "{said}");
    for file in ["art/linked.webp", "art/bare.webp", "art/more/a-private-name.webp"] {
        let (code, said) = run(&home, &repo, &["embed-prompt", file, "--read"]);
        assert!(code == 1 && said.contains("leads out of it") && !said.contains("s3cret"), "{file}: {said}");
    }
    let (code, said) = run(&home, &repo, &["embed-prompt", "--scan", "art"]);
    // `ours`, `bare` and `same`; the last has no sidecar beside its own name.
    assert!(code == 3 && said.contains("SCAN: 3 rasters, 2 missing") && !said.contains("a-private-name"), "{said}");
    for named in ["art/linked.webp", "art/bare.webp.json", "art/more"] {
        assert!(said.contains(&format!("leads out of the project: {named}\n")), "{named}: {said}");
    }
    assert!(!said.contains("node_modules") && !said.contains("README"), "{said}");
    let (code, said) = run(&home, &repo, &["embed-prompt", "--scan", "art/bare.webp"]);
    assert!(code == 3 && said.contains("MISSING: art/bare.webp"), "{said}");
    let (code, said) = run(&home, &repo, &["embed-prompt", "--scan", "art/more"]);
    assert!(code == 1 && said.contains("--scan \"art/more\" is a link"), "{said}");
    // What the user names by its own path is theirs to name.
    let own = home.join("pictures/a-private-name.webp");
    assert!(run(&home, &repo, &["embed-prompt", own.to_str().unwrap(), "--read"]).1.starts_with("s3cret\n"));
}

/// Each verb makes its files under names that a checkout can know, and asked nobody where a link in their place leads: a picture went
/// over the file of the user that `.impeccable/shots/1440x900.png` led to. No browser is started for it, so none is needed here.
#[test]
fn no_capture_goes_through_a_link() {
    let shot: &[&str] = &["shot", "page.html"];
    let views: &[&str] = &["shot", "page.html", "--full", "--view", "gray", "--sheet"];
    let first: &[&str] = &["first-viewport", "page.html", "--thesis", "h1", "--action", "a", "--capture", ".impeccable/review"];
    let measure: &[&str] = &["measure", "align", "page.html", "--overlay", "marks/a.png"];
    let motion: &[&str] = &["motion-capture", "file:///page.html", "--click", "#go", "--out-dir", ".impeccable/review/motion/normal"];
    let walk: &[&str] = &["walkthrough", "clip.webm"];
    let compact: &[&str] = &["design-compact", "--write"];
    let fonts: &[&str] = &["font-fetch", "Inter", "--out", "assets/new/fonts"];
    let (before, kept): (&[&str], &[&str]) = (&["detect", "--before", "page.html"], &["detect", "--kept", "page.html"]);
    let start = |name: &str| {
        let (d, home, repo) = scratch(name);
        put(&home.join("notes/report.json"), "mine");
        put(&repo.join("page.html"), "<h1>Hi</h1><a href=\"/x\" id=go>Go</a>");
        put(&repo.join("clip.webm"), "no film");
        put(&repo.join("src/app.js"), "ours");
        put(&repo.join("DESIGN.md"), &format!("# Our look\n\n## Colours\n\n{}", "Ink on paper, and no third colour.\n".repeat(200)));
        (d, home, repo)
    };
    let (_d, home, repo) = start("capture-control");
    let (code, said) = run(&home, &repo, before);
    assert_eq!(code, 0, "{said}");
    let saved = std::fs::read_dir(repo.join(".impeccable/wiring")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap());
    let inventory = format!(".impeccable/wiring/{}", saved.into_iter().find(|n| n.ends_with(".json")).unwrap());
    assert_eq!(run(&home, &repo, kept).0, 0);
    // The user's own choice: a folder outside of the project by its own path, and a link that stays in the project.
    link("src", &repo.join("pictures"));
    for out in [home.join("notes/new").to_str().unwrap(), "pictures"] {
        for args in [&["shot", "page.html", "--out", out][..], &["walkthrough", "clip.webm", "--out", out]] {
            let (_, said) = run(&home, &repo, args);
            assert!(!said.contains("refused"), "{args:?}: {said}");
        }
    }
    assert_eq!(run(&home, &repo, compact).0, 0);
    assert!(repo.join(".impeccable/design-full.md").is_file());

    // What the verbs could reach; the engine keeps a cache of its own elsewhere in the home.
    let all = |home: &Path| (all_of_the_users(&home.join("notes")), std::fs::read(home.join("notes.md")).unwrap(), all_of(&home.join("repo/src")));
    let mut wrong = Vec::new();
    for (args, at, to) in [
        (shot, ".impeccable/shots", "notes"),
        (shot, ".impeccable/shots", "repo/src"), // the `*` of the ignore file would be for the source too
        (shot, ".impeccable/shots", "not-there"),
        (shot, ".impeccable/shots/390x844.png", "notes.md"),
        (views, ".impeccable/shots/1440x900-full-gray.png", "notes.md"),
        (views, ".impeccable/shots/390x844-full-sheet.png", "not-there.png"),
        (first, ".impeccable/review", "notes"),
        (first, ".impeccable/review/desktop.png", "notes.md"),
        (measure, "marks", "notes"),
        (measure, "marks/a.png", "notes.md"),
        (measure, "marks/a-02.png", "notes.md"),
        (motion, ".impeccable/review/motion", "notes"),
        (motion, ".impeccable/review/motion/normal", "notes"),
        (motion, ".impeccable/review/motion/normal/report.json", "notes.md"),
        (motion, ".impeccable/review/motion/normal/frame-03.png", "notes.md"),
        (walk, ".impeccable/walkthroughs", "notes"),
        (before, ".impeccable/wiring", "notes"),
        (before, inventory.as_str(), "notes.md"),
        (kept, inventory.as_str(), "notes.md"),
        (compact, ".impeccable", "notes"),
        (fonts, "assets", "notes"),
    ] {
        let (_d, home, repo) = start("capture");
        let at = repo.join(at);
        std::fs::create_dir_all(at.parent().unwrap()).unwrap();
        link(home.join(to), &at);
        let before = all(&home);
        let (code, said) = run(&home, &repo, args);
        let what = format!("{args:?} {} -> {to}", at.display());
        if code == 0 || !(said.contains("refused, and nothing written there") || args == fonts && said.contains("resolves outside this project")) {
            wrong.push(format!("{what}: {code} {said}"));
        }
        if before != all(&home) || ["notes/new", "not-there", "not-there.png"].iter().any(|made| home.join(made).exists()) {
            wrong.push(format!("WRITTEN {what}"));
        }
    }
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}
