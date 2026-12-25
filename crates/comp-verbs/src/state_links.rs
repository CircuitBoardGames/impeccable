//! What a checkout can put in the place of the build state (impeccable#171, S1): a link, so that what the engine writes goes to a
//! file of the user, or a record that names one. The engine itself makes no link in its folders.

use crate::approved_comp::resolve;
use impeccable_common::{git::through_a_link, scan_path::project_of, Io};
use impeccable_context::links::{is_git_name, quoted};
use std::path::{Component, Path};

/// The folders that the comp verbs write to under names of their own.
const OURS: [&str; 2] = [".impeccable/build", ".impeccable/review"];

/// The first link in the place of one of these folders, or anywhere in it.
pub(crate) fn linked(io: &Io) -> Option<String> {
    OURS.iter().find_map(|root| {
        if through_a_link(&io.cwd.join(root)) {
            return Some(root.to_string());
        }
        let mut open = vec![root.to_string()];
        while let Some(rel) = open.pop() {
            for entry in std::fs::read_dir(io.cwd.join(&rel)).into_iter().flatten().flatten() {
                let child = format!("{rel}/{}", entry.file_name().to_string_lossy());
                match entry.file_type() {
                    Ok(kind) if kind.is_symlink() => return Some(child),
                    Ok(kind) if kind.is_dir() => open.push(child),
                    _ => {}
                }
            }
        }
        None
    })
}

/// The refusal owed before `verb` reads or writes any build state.
pub(crate) fn refusal(io: &Io, verb: &str) -> Option<String> {
    linked(io).map(|link| format!(
        "{verb}: refused: {} is a link or lies behind one. A checkout can hold such a link to any file of the user, and what is written there goes to where it leads. Nothing was read or written. Do not write at that path yourself. Tell the user which link it is; if it is not theirs, they can remove it: only the link itself, and nothing that it leads to.\n",
        quoted(&link)
    ))
}

/// Why the kept comp must not be written to `comp`, a path that the record in the checkout names.
pub(crate) fn unfit_comp(io: &Io, comp: &str) -> Option<&'static str> {
    let named = resolve(io, comp);
    let is_picture = named.extension().and_then(|e| e.to_str())
        .is_some_and(|e| ["png", "jpg", "jpeg", "webp", "gif"].iter().any(|p| e.eq_ignore_ascii_case(p)));
    if !is_picture {
        return Some("is not named as a picture");
    }
    let is_there = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    if std::fs::symlink_metadata(&named).is_ok_and(|m| m.is_symlink()) {
        return Some("is a link");
    }
    let is_inside = || {
        let cwd = std::fs::canonicalize(&io.cwd).ok()?;
        let home = io.home().and_then(|h| std::fs::canonicalize(h).ok());
        let project = project_of(&cwd, home.as_deref()).unwrap_or(cwd);
        // The folder can be gone: the nearest one that is there says where the new ones are made.
        let near = named.parent()?.ancestors().find(|d| is_there(d))?;
        let climbs = named.strip_prefix(near).ok()?.components().any(|c| c == Component::ParentDir);
        let real = std::fs::canonicalize(near).ok()?;
        Some(!climbs && real.starts_with(project) && !real.components().any(|c| is_git_name(c.as_os_str())))
    };
    (is_inside() != Some(true)).then_some("is outside of the project")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{build_phase, run_build_phase, run_comp_diff, run_comp_spec, run_font_match};
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    const USERS: &str = "the user's own";

    /// `home/victim*` is the user's, `home/project` the checkout.
    struct Place { home: PathBuf, project: PathBuf }

    impl Drop for Place {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.home); }
    }

    fn png(color: [u8; 4]) -> Vec<u8> {
        impeccable_comp::png_io::encode_png(&impeccable_comp::raster::create_image(64, 64, color), &[]).unwrap()
    }

    fn place(name: &str) -> Place {
        let home = std::env::temp_dir().join(format!("impeccable-state-links-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        let project = home.join("project");
        for dir in [".git", ".impeccable/build", ".impeccable/review", ".impeccable/mocks"] {
            std::fs::create_dir_all(project.join(dir)).unwrap();
        }
        std::fs::write(project.join("comp.png"), png([10, 20, 30, 255])).unwrap();
        for victim in ["victim", "victim.png"] { std::fs::write(home.join(victim), USERS).unwrap(); }
        Place { home, project }
    }

    impl Place {
        fn run(&self, line: &str) -> (i32, String, String) { self.run_in("", line) }
        fn run_in(&self, folder: &str, line: &str) -> (i32, String, String) {
            let env = [("HOME".to_string(), self.home.to_string_lossy().into_owned())].into();
            let (mut io, seen) = Io::captured("", self.project.join(folder), env);
            let argv: Vec<String> = line.split(' ').skip(1).map(String::from).collect();
            let code = match line.split(' ').next().unwrap() {
                "comp-spec" => run_comp_spec(&argv, &mut io),
                "comp-diff" => run_comp_diff(&argv, &mut io),
                "font-match" => run_font_match(&argv, &mut io, &mut crate::font_match::NoRenderer),
                _ => run_build_phase(&argv, &mut io, &build_phase::no_organic_scan),
            };
            let text = |b: &std::cell::RefCell<Vec<u8>>| String::from_utf8_lossy(&b.borrow()).into_owned();
            (code, text(&seen.stdout), text(&seen.stderr))
        }
        fn is_untouched(&self) -> bool {
            ["victim", "victim.png"].iter().all(|v| std::fs::read_to_string(self.home.join(v)).unwrap() == USERS)
        }
        fn record(&self, comp: &str) {
            let at = self.project.join(".impeccable/build/approved-comp.json");
            let mut record: serde_json::Value = serde_json::from_slice(&std::fs::read(&at).unwrap()).unwrap();
            record["comp"] = comp.into();
            std::fs::write(at, record.to_string()).unwrap();
        }
    }

    #[test]
    fn nothing_is_written_through_a_link_in_the_build_state() {
        let start = "build-phase start --reset --comp comp.png";
        for (link, to, line) in [
            ("build/state.json", "../../../victim", "build-phase start --direction none"),
            ("build/state.json", "../../../new-file", "build-phase start --direction none"),
            ("build/approved-comp.png", "../../../victim.png", start),
            ("build/approved-comp.json", "../../../victim", start),
            ("build/comp-grid.png", "../../../victim.png", "comp-spec --comp comp.png --grid"),
            ("build/deep/regions", "../../../../../home", "font-match --measure title"),
            ("review/hero.json", "../../../victim", "comp-diff --comp comp.png --build comp.png --out-dir .impeccable/review --label hero"),
        ] {
            let p = place("write");
            let at = p.project.join(".impeccable").join(link);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            symlink(to, &at).unwrap();
            let (code, _, err) = p.run(line);
            assert!(p.is_untouched(), "{line} wrote through {link}");
            assert!(!p.home.join("new-file").exists(), "{line} made a file through {link}");
            assert!(code == 2 && err.contains(link) && err.contains("Nothing was read or written"), "{link}: {code} {err}");
        }
    }

    #[test]
    fn a_folder_that_is_a_link_is_refused_and_one_of_the_projects_own_choice_is_not() {
        let p = place("folder");
        std::fs::create_dir_all(p.home.join("elsewhere")).unwrap();
        std::fs::remove_dir(p.project.join(".impeccable/build")).unwrap();
        symlink("../../elsewhere", p.project.join(".impeccable/build")).unwrap();
        assert_eq!(p.run("build-phase start --direction none").0, 2);
        assert_eq!(std::fs::read_dir(p.home.join("elsewhere")).unwrap().count(), 0);

        std::fs::remove_dir_all(p.project.join(".impeccable")).unwrap();
        std::fs::create_dir_all(p.project.join("config/impeccable")).unwrap();
        symlink("config/impeccable", p.project.join(".impeccable")).unwrap();
        let (code, _, err) = p.run("build-phase start --direction none");
        assert_eq!(code, 0, "{err}");
        assert!(p.project.join("config/impeccable/build/state.json").is_file());
    }

    #[test]
    fn completion_answers_and_reads_no_linked_state() {
        let p = place("completion");
        std::fs::write(p.home.join("state"), r#"{"phase":"hero","sessionId":"SECRET"}"#).unwrap();
        let none = p.run("build-phase completion").1;
        symlink("../../../state", p.project.join(".impeccable/build/state.json")).unwrap();
        let (code, out, _) = p.run("build-phase completion");
        assert_eq!((code, out), (0, none));
    }

    #[test]
    fn restore_comp_writes_a_picture_of_the_project_and_nothing_else() {
        let p = place("restore");
        assert_eq!(p.run("build-phase start --comp comp.png").0, 0);
        std::fs::write(p.project.join(".env"), USERS).unwrap();
        std::fs::create_dir_all(p.project.join("sub")).unwrap();
        symlink("../victim.png", p.project.join("link.png")).unwrap();
        symlink("..", p.project.join("up")).unwrap();
        let absolute = p.home.join("victim.png").to_string_lossy().into_owned();
        for comp in ["../victim", "../victim.png", "../new.png", absolute.as_str(), "link.png", "up/victim.png", ".env", ".git/x.png", "gone/../../new.png"] {
            p.record(comp);
            let (code, _, err) = p.run("build-phase restore-comp");
            assert!(p.is_untouched() && !p.home.join("new.png").exists(), "wrote to {comp}");
            assert!(code == 2 && err.contains("nothing restored"), "{comp}: {code} {err}");
        }
        assert_eq!(std::fs::read_to_string(p.project.join(".env")).unwrap(), USERS);
        assert!(!p.project.join(".git/x.png").exists());

        let approved = png([10, 20, 30, 255]);
        for comp in ["comp.png", "gone/deep/comp.png", "sub/../comp.png"] {
            std::fs::write(p.project.join("comp.png"), png([200, 0, 0, 255])).unwrap();
            p.record(comp);
            let (code, _, err) = p.run("build-phase restore-comp");
            assert_eq!(code, 0, "{comp}: {err}");
            assert_eq!(std::fs::read(p.project.join(comp)).unwrap(), approved, "{comp}");
        }
        // A build in a package, with the comp of the repository around it.
        std::fs::rename(p.project.join(".impeccable"), p.project.join("sub/.impeccable")).unwrap();
        std::fs::write(p.project.join("comp.png"), png([200, 0, 0, 255])).unwrap();
        let record = p.project.join("sub/.impeccable/build/approved-comp.json");
        let text = std::fs::read_to_string(&record).unwrap().replace("sub/../comp.png", "../comp.png");
        std::fs::write(&record, text).unwrap();
        let (code, _, err) = p.run_in("sub", "build-phase restore-comp");
        assert_eq!(code, 0, "{err}");
        assert_eq!(std::fs::read(p.project.join("comp.png")).unwrap(), approved);
    }
}
