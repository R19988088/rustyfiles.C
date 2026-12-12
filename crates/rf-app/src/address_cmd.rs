//! The address field's Enter: a place, a command (GitHub issue 14; setting `address_commands`, on by default as in Explorer) or a
//! search (setting `address_search`, on too). This file decides between them for the text confirmed with Enter, in this order:
//!
//! Explorer lets one focus the address bar, type `cmd` (or `powershell`, `wt`, `"C:\Tools\a b\x.exe" /s`) and press Enter: the
//! program starts with the open folder as its working directory and the window stays where it is. The same for this file:
//!
//! 1. the text is a PLACE, read exactly as before (`parse_location`: absolute or relative path, drive, `%VAR%`, `@alias`, `home`;
//!    `shell:` places never get here). A relative name is also tried inside the open folder, first, so a folder or file there with
//!    the typed name always wins over a program of that name. If a place exists the tab goes there.
//! 2. only when no such place exists is the text a COMMAND: the first word (or the quoted first part) is the program, the rest are
//!    its arguments as typed. The program is looked for as the Run box would (`rf_win::runcmd`), and started through the shell with
//!    the open folder as the working directory (the profile folder when the tab shows something that is not a folder on disk). The
//!    tab stays, the field shows its path again. No elevation is asked for.
//!    A full path to a program typed ALONE (no arguments) names a file that exists, so it is a place and the tab goes to that file,
//!    as the brief wants ("a folder or file that has the typed name always wins"); the same path with any argument is a command.
//! 3. neither: with the setting `address_search` (on), text that reads like a name or a pattern rather than a path ("2024 budget",
//!    "*.pdf") is a SEARCH of the whole PC — every drive our name index covers, the search the search box runs on Home — and not of
//!    the open folder alone: an address bar names a place anywhere, and a name looked for only where the tab happens to be is a
//!    name that stays hidden (the person's own words: "don't limit it to this folder").
//! 4. anything else — the setting off, or a text that names a path in its own right (a drive, a separator, `%VAR%`, `~`, `@alias`,
//!    `shell:`, a web address): the field does what it always did with a path that does not exist (the tab goes there and shows its
//!    message). Nothing is started.
//!
//! Looking at the disk, searching for the program and starting it all happen off the UI thread. The look at the disk is given
//! [`LOOK_LIMIT`]: a dead mapped drive or a slow share must not hold the field; when the disk does not answer in time the text is
//! taken as a place (what it always was), never as a program.
//!
//! A search is not run here: [`Workspace::search_from_address`] gives the text to the tab's folder view, exactly the search the
//! search box runs on Home (the name index, every indexed drive), and the tab shows its results.
//!
//! A program is started ONLY from this file, and this file is entered only from the address field's Enter handler
//! ([`Workspace::enter_address_text`], and not for a completion that was picked from the list): `parse_location`, `expand_env`, the
//! completions and every other way a path reaches the window turn text into a place and cannot start anything. A test below reads
//! the sources to keep it that way.
//!
//! This is a child module of `workspace` (see the `#[path]` line there).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rf_core::addrcmd::{self, Intent};
use rf_win::runcmd::{self, Started};

use super::*;

/// What the background work came to.
enum Outcome {
    /// A place that exists (maybe the typed name inside the open folder): go there.
    Go(PathBuf),
    /// No place and no program: the text is a search (setting `address_search`), or the field does what it did before.
    Neither,
    /// A program was started (or Windows is still starting it, or the user declined its own prompt: nothing to show).
    Started,
    /// A program was found and Windows refused to start it: the message to show.
    Failed(String),
}

impl Workspace {
    /// The address field's Enter. `from_completion`: the text is a completion that was picked in the list (arrow keys), which is a
    /// place by construction and never a command.
    ///
    /// Called by the Enter handler of the address field only.
    pub(super) fn enter_address_text(&mut self, text: String, from_completion: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(loc) = parse_location(&text) else {
            self.focus_active(window, cx);
            cx.notify();
            return;
        };
        let typed = match &loc {
            Location::Path(p) => p.clone(),
            _ => PathBuf::new(),
        };
        let tab = self.active_tab().clone();
        let open_dir = match tab.read(cx).location() {
            Location::Path(p) if !rf_win::ftp::is_ftp(p) && rf_win::network::server_root(p).is_none() && crate::archive_view::split(p).is_none() => Some(p.clone()),
            _ => None,
        };
        if self.picker.is_some() {
            if let Location::Path(p) = &loc {
                let candidate = resolve_typed_path(p, open_dir.as_deref());
                if picker_file_check_possible(p, &candidate, &text, from_completion) {
                    let probe = candidate.clone();
                    let work = cx.background_spawn(async move { path_is_file_in_time(&probe, Instant::now()) });
                    self.focus_active(window, cx);
                    cx.spawn_in(window, async move |this, cx| {
                        let is_file = work.await;
                        let _ = this.update_in(cx, |ws, window, cx| ws.finish_picker_address(is_file, candidate, tab, window, cx));
                    })
                    .detach();
                    cx.notify();
                    return;
                }
                let dest = if p.is_relative() && open_dir.is_some() { Location::Path(candidate) } else { loc };
                self.navigate(dest, window, cx);
                self.focus_active(window, cx);
                cx.notify();
                return;
            }
            self.navigate(loc, window, cx);
            self.focus_active(window, cx);
            cx.notify();
            return;
        }
        let command_possible = command_possible(
            matches!(loc, Location::Path(_)),
            from_completion,
            self.picker.is_some(),
            cx.global::<crate::settings::Settings>().address_commands,
            &text,
            typed.is_relative() && open_dir.is_some(),
        );
        // (setting `address_search`) where a text that names no place is looked for: everywhere our name index covers — the empty
        // root the search box uses on Home — and never "just here". Every page gets that answer: Home, a folder, a search already
        // running, an archive, an FTP site. It used to be the open folder only, and None on a page that is no folder of the disk;
        // then a name typed again over a search's results opened as a path (the empty "folder not found" page the person saw with
        // the text standing in the breadcrumb), and a name typed in a folder was found only if it lived in that folder.
        let search_root: Option<PathBuf> = Some(PathBuf::new());
        let query = (cx.global::<crate::settings::Settings>().address_search && !from_completion).then(|| search_text(&text)).flatten();
        if !command_possible && query.is_none() {
            // the way it always was: go to the place
            self.navigate(loc, window, cx);
            self.focus_active(window, cx);
            cx.notify();
            return;
        }
        let work = cx.background_spawn(async move { resolve_and_run(&text, &typed, open_dir.as_deref(), command_possible) });
        self.focus_active(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let outcome = work.await;
            let _ = this.update_in(cx, |ws, window, cx| ws.finish_address_text(outcome, tab, loc, query, search_root, window, cx));
        })
        .detach();
        cx.notify();
    }

    fn finish_address_text(
        &mut self,
        outcome: Outcome,
        tab: Entity<FolderView>,
        typed: Location,
        query: Option<String>,
        search_root: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let go = |ws: &mut Self, loc: Location, window: &mut Window, cx: &mut Context<Self>| {
            if ws.tabs.get(ws.active).is_some_and(|t| t.view() == &tab) {
                ws.navigate(loc, window, cx);
            } else {
                // the user switched tabs in the meantime: the answer belongs to the tab that asked
                tab.update(cx, |v, cx| v.navigate(loc, cx));
            }
        };
        match outcome {
            Outcome::Go(p) => go(self, Location::Path(p), window, cx),
            // (setting `address_search`) no place went by that name: the text is searched for instead of being opened
            Outcome::Neither => match (query, search_root) {
                (Some(q), Some(root)) => self.search_from_address(q, root, tab.clone(), window, cx),
                _ => go(self, typed, window, cx),
            },
            Outcome::Started => {}
            Outcome::Failed(why) => {
                use crate::prompt::{Button, Kind};
                crate::prompt::show(t!("Program başlatılamadı"), Some(why), None, vec![Button::new(t!("Tamam"), Kind::Primary, |_, _, _| Ok(()))], window, cx);
            }
        }
        cx.notify();
    }

    fn finish_picker_address(&mut self, is_file: bool, candidate: PathBuf, tab: Entity<FolderView>, window: &mut Window, cx: &mut Context<Self>) {
        if is_file && self.picker.is_some() {
            crate::picker::pick_address_file(self, tab, candidate, window, cx);
            cx.notify();
            return;
        }
        let loc = Location::Path(candidate);
        if self.tabs.get(self.active).is_some_and(|t| t.view() == &tab) {
            self.navigate(loc, window, cx);
        } else {
            tab.update(cx, |v, cx| v.navigate(loc, cx));
        }
        cx.notify();
    }
}

fn has_trailing_sep(raw: &str) -> bool {
    raw.trim().trim_matches('"').ends_with(['\\', '/'])
}

fn picker_file_check_possible(typed: &Path, candidate: &Path, raw_text: &str, from_completion: bool) -> bool {
    !from_completion
        && !has_trailing_sep(raw_text)
        && !rf_win::ftp::is_ftp(typed)
        && rf_win::network::server_root(typed).is_none()
        && candidate.is_absolute()
        && candidate.parent().is_some()
}

/// Is this Enter allowed to look at the disk and maybe start a program? Not for a completion that was picked, nor while a picker is
/// open, nor with the setting off, nor for text that is not a path (`home`). Text that can only be a place goes there at once
/// (no disk look), except a relative name while a folder is open: that is read against the open folder, which takes the look.
fn command_possible(is_path: bool, from_completion: bool, picker_open: bool, enabled: bool, text: &str, relative_in_open_dir: bool) -> bool {
    is_path && !from_completion && !picker_open && enabled && (relative_in_open_dir || !addrcmd::is_plain_place(text))
}

/// The text as a search, when it reads like a name or a pattern rather than a path: `rapor`, `2024 budget`, `*.pdf`. A text that
/// names a place in its own right — a drive (`C:`), a separator (`docs\`, `\\server`), `%VAR%`, `~`, `@alias`, a `shell:` place, a web
/// address — is left to the place/command path and shows what it always showed (setting `address_search`).
fn search_text(text: &str) -> Option<String> {
    let t = text.trim().trim_matches('"').trim();
    let bytes = t.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let place_like = t.is_empty()
        || t == "."
        || t == ".."
        || drive
        || t.contains(['\\', '/'])
        || t.to_lowercase().starts_with("shell:")
        || t.starts_with(['%', '~', '@']);
    (!place_like).then(|| t.to_string())
}

/// How long the look at the disk may take in all. Past it the text is taken as a place (see the module doc).
const LOOK_LIMIT: Duration = Duration::from_millis(1500);

/// Runs `f` on a thread of its own and waits for it at most `limit`. `None` when it was not done in time (the thread runs on and
/// its answer is dropped; a file call that hangs on a dead share ends when the network gives up).
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new().name("rf-addr-look".into()).spawn(move || drop(tx.send(f()))).ok()?;
    rx.recv_timeout(limit).ok()
}

/// [`path_exists`] with the shared time limit of one Enter. A path that cannot be answered in time counts as existing: the tab goes
/// there (as it did before this feature) and shows its own message, and nothing is started on a guess.
fn path_exists_in_time(p: &Path, began: Instant) -> bool {
    let left = LOOK_LIMIT.saturating_sub(began.elapsed()).max(Duration::from_millis(1));
    let p = p.to_path_buf();
    within(left, move || path_exists(&p)).unwrap_or_else(|| {
        log::warn!("address command: the disk did not answer in time; the text is taken as a place");
        true
    })
}

fn path_is_file_in_time(p: &Path, began: Instant) -> bool {
    let left = LOOK_LIMIT.saturating_sub(began.elapsed()).max(Duration::from_millis(1));
    let p = p.to_path_buf();
    within(left, move || std::fs::metadata(&p).is_ok_and(|m| m.is_file())).unwrap_or_else(|| {
        log::warn!("picker address: the disk did not answer in time; treating as folder");
        false
    })
}

/// The readings of the typed path as a place, in the order they are tried, with `.` and `..` folded away. A relative name is read
/// against the open folder ONLY when there is one: the folder of the process (the system folder after an autostart) is not where the
/// user is looking, and a file there must not hide a program (`notepad.exe`).
fn resolve_typed_path(typed: &Path, open_dir: Option<&Path>) -> PathBuf {
    let one = match open_dir.filter(|_| typed.is_relative()) {
        Some(dir) => dir.join(typed),
        None => typed.to_path_buf(),
    };
    addrcmd::normalize_lexical(&one)
}

fn place_readings(typed: &Path, open_dir: Option<&Path>) -> Vec<PathBuf> {
    vec![resolve_typed_path(typed, open_dir)]
}

/// Does `p` exist (a folder or a file)? A path that exists but cannot be read counts: it is a place, and the folder view says why
/// it cannot be opened.
fn path_exists(p: &Path) -> bool {
    match std::fs::metadata(p) {
        Ok(_) => true,
        Err(e) => e.kind() == std::io::ErrorKind::PermissionDenied,
    }
}

/// The folder a started program gets as its working directory: the open folder when it is a folder on the disk, else the profile
/// folder.
fn working_dir(open_dir: Option<&Path>) -> PathBuf {
    open_dir.filter(|d| d.is_dir()).map(Path::to_path_buf).or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from(r"C:\"))
}

/// Place or command or neither, and the starting itself. Runs on a worker thread. `commands` says whether a text that names no place
/// may be started as a program (the setting, the list, and never for a picked completion): off, the text is only looked at as a place
/// and a search may have it.
fn resolve_and_run(text: &str, typed: &Path, open_dir: Option<&Path>, commands: bool) -> Outcome {
    let began = Instant::now();
    match addrcmd::decide(text, &place_readings(typed, open_dir), &|p| path_exists_in_time(p, began)) {
        Intent::Place(p) => Outcome::Go(p),
        Intent::Neither => Outcome::Neither,
        Intent::Command(_) if !commands => Outcome::Neither,
        Intent::Command(readings) => {
            let dir = working_dir(open_dir);
            let Some(found) = runcmd::find(&readings, &dir) else { return Outcome::Neither };
            match runcmd::start(&found, &dir) {
                Started::Yes => {
                    log::info!("address command: started (arguments: {} characters)", found.args.chars().count());
                    Outcome::Started
                }
                Started::Declined => {
                    log::info!("address command: the program's own prompt was declined");
                    Outcome::Started
                }
                Started::Pending => {
                    log::warn!("address command: still starting when the wait ended");
                    Outcome::Started
                }
                Started::Failed(why) => {
                    log::warn!("address command: {why}");
                    Outcome::Failed(why)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    fn sources() -> Vec<(PathBuf, String)> {
        fn walk(dir: &std::path::Path, out: &mut Vec<(PathBuf, String)>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    out.push((p.clone(), std::fs::read_to_string(&p).unwrap()));
                }
            }
        }
        let mut out = Vec::new();
        walk(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
        out
    }

    /// Starting a program from typed text is reachable from one place: the Enter handler of the address field.
    #[test]
    fn only_the_enter_handler_can_reach_the_code_that_starts_programs() {
        let all = sources();
        for (path, text) in &all {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name == "address_cmd.rs" {
                continue;
            }
            assert!(!text.contains("runcmd::"), "{name} reaches rf_win::runcmd");
            // no module next to workspace.rs (they can all see a `pub(super)` method) may call the Enter handler's entry point
            if name != "workspace.rs" {
                assert!(!text.contains("enter_address_text("), "{name} calls enter_address_text");
            }
        }
        let (_, ws) = all.iter().find(|(p, _)| p.file_name().is_some_and(|n| n == "workspace.rs")).expect("workspace.rs");
        assert_eq!(ws.matches("enter_address_text(").count(), 1, "one caller");
        let at = ws.find("enter_address_text(").unwrap();
        // the source has multi-byte text: move the start of the slice back to a character boundary
        let mut start = at.saturating_sub(2500);
        while !ws.is_char_boundary(start) {
            start -= 1;
        }
        let before = &ws[start..at];
        assert!(before.contains("InputEvent::PressEnter"), "the caller is the address field's Enter handler");
        // the pure place parsers know nothing of programs
        let parse = &ws[ws.find("fn parse_location").unwrap()..ws.find("fn expand_env").unwrap()];
        assert!(!parse.contains("address_cmd") && !parse.contains("runcmd") && !parse.contains("spawn"));
    }

    #[test]
    fn the_address_field_looks_at_the_disk_only_when_it_may() {
        use super::command_possible as ok;
        // (is_path, from_completion, picker_open, enabled, text, relative_in_open_dir)
        assert!(ok(true, false, false, true, "cmd /k dir", false));
        // the setting is off: the way it always was
        assert!(!ok(true, false, false, false, "cmd /k dir", false));
        // a completion that was picked, or a picker that is open, never starts anything
        assert!(!ok(true, true, false, true, "cmd /k dir", false));
        assert!(!ok(true, false, true, true, "cmd /k dir", false));
        // text that is not a path (home, shell places)
        assert!(!ok(false, false, false, true, "home", false));
        // text that can only be a place goes there without a look...
        assert!(!ok(true, false, false, true, r"\\server\share", false));
        assert!(!ok(true, false, false, true, r"C:\Users\", false));
        // ...but a relative name with a folder open is read against that folder, which takes a look ('docs\' like 'docs')
        assert!(ok(true, false, false, true, r"docs\", true));
        // a command that ends with a separator is a command
        assert!(ok(true, false, false, true, r"cmd /k cd C:\", false));
    }

    #[test]
    fn a_relative_name_is_read_against_the_open_folder_only_and_dots_are_folded() {
        use super::place_readings;
        use std::path::Path;
        let open = Path::new(r"C:\a\b");
        // the folder of the process is not a second reading (a cmd.exe there must not hide the program)
        assert_eq!(place_readings(Path::new("cmd.exe"), Some(open)), vec![PathBuf::from(r"C:\a\b\cmd.exe")]);
        assert_eq!(place_readings(Path::new(".."), Some(open)), vec![PathBuf::from(r"C:\a")]);
        assert_eq!(place_readings(Path::new(r"..\c"), Some(open)), vec![PathBuf::from(r"C:\a\c")]);
        assert_eq!(place_readings(Path::new(r"docs\"), Some(open)), place_readings(Path::new("docs"), Some(open)));
        // no folder open: the text is read as it always was
        assert_eq!(place_readings(Path::new("cmd.exe"), None), vec![PathBuf::from("cmd.exe")]);
        // an absolute path ignores the open folder
        assert_eq!(place_readings(Path::new(r"D:\x\..\y"), Some(open)), vec![PathBuf::from(r"D:\y")]);
    }

    #[test]
    fn a_slow_disk_look_is_cut_short() {
        use std::time::{Duration, Instant};
        assert_eq!(super::within(Duration::from_secs(5), || 7), Some(7));
        let t = Instant::now();
        assert_eq!(super::within(Duration::from_millis(30), || std::thread::sleep(Duration::from_millis(600))), None);
        assert!(t.elapsed() < Duration::from_millis(400));
        // a path that is not there answers "no" at once, with the whole limit still ahead
        let missing = std::env::temp_dir().join(format!("rf-addrcmd-missing-{}", std::process::id()));
        assert!(!super::path_exists_in_time(&missing, Instant::now()));
    }

    #[test]
    fn a_relative_name_is_tried_inside_the_open_folder_first_and_a_program_only_when_no_place_exists() {
        let root = std::env::temp_dir().join(format!("rf-addrcmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("cmd")).unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        // a folder of the same name as the program wins
        assert!(matches!(super::resolve_and_run("cmd", std::path::Path::new("cmd"), Some(&root), true), super::Outcome::Go(p) if p == root.join("cmd")));
        assert!(matches!(super::resolve_and_run("docs", std::path::Path::new("docs"), Some(&root), true), super::Outcome::Go(p) if p == root.join("docs")));
        // an absolute place that exists
        assert!(matches!(super::resolve_and_run(&root.to_string_lossy(), &root, None, true), super::Outcome::Go(p) if p == root));
        // neither a place nor a program: nothing is started
        assert!(matches!(super::resolve_and_run("no-such-thing-rustyfiles", std::path::Path::new("no-such-thing-rustyfiles"), Some(&root), true), super::Outcome::Neither));
        assert!(matches!(super::resolve_and_run("https://example.com", std::path::Path::new("https://example.com"), Some(&root), true), super::Outcome::Neither));
        assert!(matches!(super::resolve_and_run(r"Z:\no\such\dir", std::path::Path::new(r"Z:\no\such\dir"), None, true), super::Outcome::Neither));
        // the setting off: a name is only looked at as a place, and never started (`cmd` is no folder of the open one, and no
        // folder of the test's own is named that here)
        assert!(matches!(super::resolve_and_run("cmd", std::path::Path::new("cmd"), None, false), super::Outcome::Neither));
        assert!(matches!(super::resolve_and_run("docs", std::path::Path::new("docs"), Some(&root), false), super::Outcome::Go(p) if p == root.join("docs")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn what_reads_like_a_search_and_what_reads_like_a_path() {
        use super::search_text;
        // a name, a phrase, a pattern: looked for
        for t in ["rapor", "2024 budget", "  yıl sonu  ", "*.pdf", "notes.txt", ".gitignore", "10:30 meeting"] {
            assert_eq!(search_text(t).as_deref(), Some(t.trim()), "{t}");
        }
        // a place in its own right, a variable, an alias, a web address: never searched
        for t in [
            "C:", "c:/", r"C:\Users", r"\\server\share", r"docs\sub", "docs/", "%USERPROFILE%", "~", r"~\Downloads", "@proje",
            "shell:Downloads", "https://example.com", ".", "..", "   ", "",
        ] {
            assert_eq!(search_text(t), None, "{t}");
        }
        // quotes around a phrase are only the box's
        assert_eq!(search_text("\"yıl sonu raporu\"").as_deref(), Some("yıl sonu raporu"));
    }

    #[test]
    fn picker_address_only_checks_disk_for_plausible_file_paths() {
        use super::{picker_file_check_possible, resolve_typed_path};
        use std::path::Path;

        let open = Path::new(r"C:\Users\tb\Documents");
        let check = |raw: &str, typed: &str, open_dir: Option<&Path>, from_completion: bool| {
            let t = Path::new(typed);
            let c = resolve_typed_path(t, open_dir);
            picker_file_check_possible(t, &c, raw, from_completion)
        };

        assert!(check(r"C:\a\b.xpi", r"C:\a\b.xpi", None, false));
        assert!(check(r#""C:\a\b.zip""#, r"C:\a\b.zip", None, false));
        assert!(check("C:/a/b.txt", "C:/a/b.txt", None, false));
        assert!(check(r"\\nas\share\file.txt", r"\\nas\share\file.txt", None, false));
        assert!(check("file.xpi", "file.xpi", Some(open), false));

        assert!(!check("file.xpi", "file.xpi", None, false), "relative without open_dir");
        assert!(!check(r"C:\a\b.xpi", r"C:\a\b.xpi", None, true), "picked from completion");
        assert!(!check(r"C:\a\dir\", r"C:\a\dir\", None, false), "trailing backslash");
        assert!(!check("C:/a/dir/", "C:/a/dir/", None, false), "trailing forward slash");
        assert!(!check(r"C:\", r"C:\", None, false), "drive root");
        assert!(!check(r"\\nas", r"\\nas", None, false), "server root");
        assert!(!check(r"\\nas\share", r"\\nas\share", None, false), "share root");
        assert!(!check("ftp://host/file.txt", "ftp://host/file.txt", None, false), "FTP path");
    }

    #[test]
    fn picker_file_check_distinguishes_files_archives_dirs_and_missing_paths() {
        use std::time::Instant;
        let root = std::env::temp_dir().join(format!("rf-picker-addr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let txt = root.join("note.txt");
        let xpi = root.join("ext.xpi");
        let zip = root.join("pack.zip");
        std::fs::write(&txt, b"hi").unwrap();
        std::fs::write(&xpi, b"PK").unwrap();
        std::fs::write(&zip, b"PK").unwrap();

        assert!(super::path_is_file_in_time(&txt, Instant::now()));
        assert!(super::path_is_file_in_time(&xpi, Instant::now()));
        assert!(super::path_is_file_in_time(&zip, Instant::now()));
        assert!(!super::path_is_file_in_time(&root.join("sub"), Instant::now()));
        assert!(!super::path_is_file_in_time(&root.join("missing.txt"), Instant::now()));

        let _ = std::fs::remove_dir_all(&root);
    }
}
