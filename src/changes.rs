//! Changes to files on the server, which she may only suggest.
//!
//! A change replaces some whole lines of one text file, or creates a file.
//! The owner sees exactly those lines. When they approve, she keeps the old
//! file in `<data>/changes` and logs the diff in `<data>/changes/log.md`.
//!
//! She never runs commands this way, and her own data, program and service
//! file are off limits, or she could lift her own limits.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::agent::tools::is_secret_file;
use crate::jobs::queue::{Queue, db};
use crate::jobs::worker::{append, replace};
use crate::memory::looks_secret;
use crate::skills::full_diff;
use crate::suggestions::{Refused, Suggestion, Target};

/// Shorter than a chat message, so the owner always sees all of it.
/// Counted as Telegram counts.
const MAX_UNITS: usize = 3000;
const MAX_FILE_BYTES: u64 = 1024 * 1024;

/// Checks a change she wants to suggest. Returns the file's real path.
/// `old` is `None` for a new file.
pub fn check(
    data_dir: &Path,
    path: &str,
    old: Option<&str>,
    new: &str,
    why: &str,
) -> Result<String, String> {
    if why.is_empty() {
        return Err("say why, in one or two sentences".to_owned());
    }
    let too_long = || {
        Err(format!(
            "it is longer than {MAX_UNITS} characters. Suggest a smaller change"
        ))
    };
    // Before comparing the two, which takes memory for every pair of lines.
    // The owner sees every line of both, so nothing that fits is refused.
    if shown_units(old.unwrap_or_default()) > MAX_UNITS || shown_units(new) > MAX_UNITS {
        return too_long();
    }
    for text in [path, old.unwrap_or_default(), new, why] {
        if text.chars().any(is_hidden) {
            return Err("it has invisible characters, which the owner could not see".to_owned());
        }
        // A long folder name can look like a key, but a path is no secret.
        if text != path && text.lines().any(looks_secret) {
            return Err(
                "a line looks like it holds a password or a key. Describe this change in your \
                 report instead, without the secret"
                    .to_owned(),
            );
        }
    }
    let shown = details(old, new, why).encode_utf16().count() + path.len();
    if shown > MAX_UNITS {
        return too_long();
    }
    let real = resolve(data_dir, path, old.is_none())?;
    match old {
        Some(old) => {
            let text = read(&real).map_err(|error| format!("could not read '{path}': {error}"))?;
            edit(&text, old, new)?;
        }
        None if new.trim().is_empty() => return Err("the new file would be empty".to_owned()),
        None => {}
    }
    Ok(shown_path(&real))
}

/// What the lines of a text take up in `details`, at the least: each has a
/// sign and a space before it, and all but the last a line break after it.
fn shown_units(text: &str) -> usize {
    let lines = text.lines().map(|line| line.encode_utf16().count() + 3);
    lines.sum::<usize>().saturating_sub(1)
}

/// What the owner gets to judge: the reason, then every line involved.
pub fn details(old: Option<&str>, new: &str, why: &str) -> String {
    format!("{why}\n\n{}", full_diff(old.unwrap_or_default(), new))
}

/// The new text of a file that is being written, next to the copy of the old
/// one. It is there only while a change is carried out, so finding it later
/// means that a crash cut the change off.
fn applying(data_dir: &Path, id: i64) -> PathBuf {
    data_dir.join("changes").join(format!("{id}.applying"))
}

fn before(data_dir: &Path, id: i64) -> PathBuf {
    data_dir.join("changes").join(format!("{id}.before"))
}

/// How far a change got that was cut off.
enum CutOff {
    /// The file is as it was.
    Untouched,
    /// The file has the first part of the new text, or all of it.
    Written { whole: bool, text: String },
    /// Something else is in the file.
    Unknown,
}

/// Looks for a change that was approved and then cut off.
fn cut_off(data_dir: &Path, suggestion: &Suggestion, path: &str) -> Option<CutOff> {
    let text = std::fs::read_to_string(applying(data_dir, suggestion.id)).ok()?;
    let file = Path::new(path);
    if file.symlink_metadata().is_err() && suggestion.base.is_none() {
        return Some(CutOff::Untouched);
    }
    // It must still be the very file the owner approved.
    let same = file
        .canonicalize()
        .is_ok_and(|real| shown_path(&real) == path);
    let Some(now) = read(file).ok().filter(|_| same) else {
        return Some(CutOff::Unknown);
    };
    let old = std::fs::read_to_string(before(data_dir, suggestion.id));
    Some(
        if suggestion.base.is_some() && old.is_ok_and(|old| old == now) {
            CutOff::Untouched
        } else if text.starts_with(&now) {
            CutOff::Written {
                whole: text == now,
                text,
            }
        } else {
            CutOff::Unknown
        },
    )
}

/// Whether a crash cut this change off.
pub fn is_cut_off(data_dir: &Path, suggestion: &Suggestion) -> bool {
    matches!(suggestion.target, Target::Server(_)) && applying(data_dir, suggestion.id).exists()
}

/// Call once the owner's word on a change is stored.
pub fn settled(data_dir: &Path, id: i64) {
    let _ = std::fs::remove_file(applying(data_dir, id));
}

/// Checks that a change can still be rejected: one that was approved and cut
/// off may be in the file already.
pub fn check_reject(data_dir: &Path, suggestion: &Suggestion) -> Result<(), String> {
    let Target::Server(path) = &suggestion.target else {
        return Ok(());
    };
    match cut_off(data_dir, suggestion, path) {
        None | Some(CutOff::Untouched) => Ok(()),
        Some(_) => Err(format!(
            "it was approved before, and a crash cut it off while '{path}' was written. Approve \
             it again to finish it; the file as it was is in {}",
            before(data_dir, suggestion.id).display()
        )),
    }
}

/// Carries out an approved change, or finishes one that a crash cut off.
pub fn apply(queue: &Queue, data_dir: &Path, suggestion: &Suggestion) -> Result<String, Refused> {
    let Target::Server(path) = &suggestion.target else {
        return Err(Refused::Stale("it is not a change to a file".to_owned()));
    };
    let trouble = |what: &str, error: &dyn std::fmt::Display| {
        Refused::Trouble(format!(
            "could not {what} '{path}': {error}. The suggestion still waits, so you can give me \
             access and approve it again, or make the change yourself and reject it"
        ))
    };
    let kept = before(data_dir, suggestion.id);
    let marker = applying(data_dir, suggestion.id);
    match cut_off(data_dir, suggestion, path) {
        None | Some(CutOff::Untouched) => {}
        Some(CutOff::Written { whole, text }) => {
            if !whole {
                std::fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .and_then(|file| overwrite(file, &text))
                    .map_err(|error| trouble("finish writing", &error))?;
            }
            return Ok(done(queue, data_dir, suggestion, path));
        }
        Some(CutOff::Unknown) => {
            return Err(Refused::Stale(format!(
                "a crash cut this change off, and '{path}' is neither as it was nor as it should \
                 be. Please look at it. What it should be is in {}, and what it was, if it was \
                 there, in {}",
                marker.display(),
                kept.display()
            )));
        }
    }

    let old = suggestion.base.as_deref();
    let real = resolve(data_dir, path, old.is_none()).map_err(Refused::Stale)?;
    if shown_path(&real) != *path {
        return Err(Refused::Stale(format!("'{path}' leads somewhere else now")));
    }
    if let Some(old) = old {
        let text = read(&real).map_err(|error| trouble("read", &error))?;
        let after = edit(&text, old, &suggestion.change).map_err(Refused::Stale)?;
        // Written in place, so its owner and permissions stay as they are.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&real)
            .map_err(|error| trouble("write to", &error))?;
        replace(&kept, &text).map_err(|error| trouble("keep a copy of", &error))?;
        replace(&marker, &after).map_err(|error| trouble("keep a copy of", &error))?;
        if let Err(error) = overwrite(file, &after) {
            let state = if std::fs::write(&real, &text).is_ok() {
                settled(data_dir, suggestion.id);
                "it is as it was"
            } else {
                "IT IS DAMAGED NOW"
            };
            return Err(trouble(
                "write to",
                &format!("{error}; {state}, and a copy is in {}", kept.display()),
            ));
        }
    } else {
        let mut text = suggestion.change.trim_end().to_owned();
        text.push('\n');
        replace(&marker, &text).map_err(|error| trouble("keep a copy of", &error))?;
        let created = std::fs::File::create_new(&real).and_then(|file| {
            overwrite(file, &text).inspect_err(|_| {
                let _ = std::fs::remove_file(&real);
            })
        });
        if let Err(error) = created {
            settled(data_dir, suggestion.id);
            return Err(trouble("create", &error));
        }
    }
    Ok(done(queue, data_dir, suggestion, path))
}

fn overwrite(mut file: std::fs::File, text: &str) -> std::io::Result<()> {
    file.set_len(0)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

/// Logs a change that is in the file, and says so.
fn done(queue: &Queue, data_dir: &Path, suggestion: &Suggestion, path: &str) -> String {
    let log = data_dir.join("changes").join("log.md");
    let title = format!("{path} (suggestion {})\n", suggestion.id);
    // It may be there already when a crash came after it.
    let known = std::fs::read_to_string(&log).is_ok_and(|text| text.contains(&title));
    let logged = if known {
        Ok(())
    } else {
        now(queue).and_then(|now| {
            let entry = format!("## {now} {title}\n{}\n", suggestion.details());
            append(&log, &entry).map_err(|error| error.to_string())
        })
    };
    let kept = before(data_dir, suggestion.id);
    let kept = if suggestion.base.is_some() {
        format!(" The file as it was is in {}.", kept.display())
    } else {
        String::new()
    };
    match logged {
        Ok(()) => format!("Applied, and logged in {}.{kept}", log.display()),
        Err(error) => format!("Applied, but could not log it: {error}.{kept}"),
    }
}

fn now(queue: &Queue) -> Result<String, String> {
    queue
        .conn
        .query_row("SELECT datetime('now', 'localtime')", [], |row| row.get(0))
        .map_err(db)
}

/// Finds the real file behind a path, and refuses those that are off limits.
fn resolve(data_dir: &Path, path: &str, is_new: bool) -> Result<PathBuf, String> {
    let asked = Path::new(path);
    if !asked.is_absolute() {
        return Err(format!("'{path}' is not an absolute path"));
    }
    let not_found = |error| format!("could not find '{path}': {error}");
    let real = if is_new {
        if asked.symlink_metadata().is_ok() {
            return Err(format!(
                "'{path}' exists already. Give the old text to change it"
            ));
        }
        let (Some(folder), Some(name)) = (asked.parent(), asked.file_name()) else {
            return Err(format!("'{path}' is not a file"));
        };
        folder.canonicalize().map_err(not_found)?.join(name)
    } else {
        let real = asked.canonicalize().map_err(not_found)?;
        if !real.is_file() {
            return Err(format!("'{path}' is not a regular file"));
        }
        real
    };

    let data_dir = data_dir
        .canonicalize()
        .map_err(|error| format!("could not find the data folder: {error}"))?;
    let program = std::env::current_exe().and_then(|program| program.canonicalize());
    // Her update runs as root, so its units matter even more.
    let own_service = real.components().any(|part| {
        let name = part.as_os_str().to_string_lossy().to_lowercase();
        name.starts_with("wren.service") || name.starts_with("wren-update.")
    });
    if real.starts_with(&data_dir) || program.is_ok_and(|program| program == real) || own_service {
        return Err(format!(
            "'{path}' is part of Wren herself, which only the owner changes"
        ));
    }
    if is_secret_file(asked) || is_secret_file(&real) {
        return Err(format!("'{path}' looks like a secret or key file"));
    }
    if real.to_str().is_none() {
        return Err(format!("'{path}' has a name that is not plain text"));
    }
    Ok(real)
}

/// The path without the prefix Windows gives to real paths.
pub fn shown_path(path: &Path) -> String {
    let path = path.to_string_lossy();
    path.strip_prefix(r"\\?\").unwrap_or(&path).to_owned()
}

fn read(path: &Path) -> std::io::Result<String> {
    if std::fs::metadata(path)?.len() > MAX_FILE_BYTES {
        return Err(std::io::Error::other("it is too large"));
    }
    std::fs::read_to_string(path)
}

/// Replaces the lines `old`, which must be in the text exactly once.
/// Everything else stays as it is, down to the line endings.
fn edit(text: &str, old: &str, new: &str) -> Result<String, String> {
    let old: Vec<&str> = old.lines().collect();
    if old.iter().all(|line| line.trim().is_empty()) {
        return Err("the old text is empty".to_owned());
    }
    if old == new.lines().collect::<Vec<_>>() {
        return Err("it changes nothing".to_owned());
    }
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let bare: Vec<&str> = text.lines().collect();
    let places: Vec<usize> = (0..bare.len())
        .filter(|start| bare[*start..].starts_with(&old))
        .collect();
    let start = match places[..] {
        [start] => start,
        [] => return Err("the old text is not in the file as whole lines".to_owned()),
        _ => return Err("the old text is in the file more than once. Add lines around it".into()),
    };
    let ending = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut result = lines[..start].concat();
    for line in new.lines() {
        result.push_str(line);
        result.push_str(ending);
    }
    result.push_str(&lines[start + old.len()..].concat());
    Ok(result)
}

/// Characters that make a text look different from what it is.
pub fn is_hidden(c: char) -> bool {
    (c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{check, edit};
    use crate::jobs::queue::Queue;
    use crate::jobs::queue::tests::memory_queue;
    use crate::notices;
    use crate::suggestions::{finish_cut_off, judge, suggest_change, waiting};

    /// A data folder, and a folder that stands for the rest of the server.
    fn folders(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("wren-change-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (data, server) = (root.join("data"), root.join("server"));
        std::fs::create_dir_all(&data).expect("create");
        std::fs::create_dir_all(&server).expect("create");
        (data, server)
    }

    fn text(path: &Path) -> &str {
        path.to_str().expect("a plain path")
    }

    fn suggested(queue: &Queue, data: &Path, file: &Path, old: Option<&str>, new: &str) -> i64 {
        suggest_change(queue, data, text(file), old, new, "It fills\nthe disk.").expect("suggests");
        waiting(queue).expect("list").last().expect("one").id
    }

    #[test]
    fn edits_whole_lines_that_are_there_once() {
        let file = "a {\r\n  x\r\n}\r\nb {\r\n  x\r\n}";
        assert_eq!(
            edit(file, "b {\n  x", "b {\n  y\n  z").as_deref(),
            Ok("a {\r\n  x\r\n}\r\nb {\r\n  y\r\n  z\r\n}")
        );
        assert_eq!(edit("a\nb\nc\n", "b\n", "").as_deref(), Ok("a\nc\n"));
        assert!(edit(file, "  x", "  y").is_err(), "twice");
        assert!(edit(file, "x", "y").is_err(), "part of a line");
        assert!(edit(file, "", "y").is_err());
        assert!(edit("a\n", "a", "a\n").is_err(), "changes nothing");
    }

    #[test]
    fn an_approved_change_is_applied_and_logged_with_its_diff() {
        let (queue, (data, server)) = (memory_queue(), folders("apply"));
        let file = server.join("logrotate.conf");
        std::fs::write(&file, "weekly\nrotate 52\ncompress\n").expect("write");
        let id = suggested(
            &queue,
            &data,
            &file,
            Some("weekly\nrotate 52"),
            "weekly\nrotate 4",
        );

        let waits = waiting(&queue).expect("list").remove(0);
        assert!(waits.question().contains("logrotate.conf"));
        let shown = "It fills the disk.\n\n  weekly\n- rotate 52\n+ rotate 4";
        assert_eq!(waits.details(), shown);
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "weekly\nrotate 52\ncompress\n",
            "nothing happens before the owner's word"
        );

        let said = judge(&queue, &data, id, true).expect("applies");
        assert!(said.starts_with("Applied, and logged"), "{said}");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "weekly\nrotate 4\ncompress\n"
        );
        let log = std::fs::read_to_string(data.join("changes").join("log.md")).expect("the log");
        assert!(log.contains("logrotate.conf (suggestion 1)"), "{log}");
        assert!(log.contains(shown), "{log}");
        let kept = std::fs::read_to_string(data.join("changes").join("1.before")).expect("a copy");
        assert_eq!(kept, "weekly\nrotate 52\ncompress\n");

        let new = server.join("new.conf");
        let id = suggested(&queue, &data, &new, None, "daily");
        judge(&queue, &data, id, true).expect("creates");
        assert_eq!(std::fs::read_to_string(&new).expect("read"), "daily\n");
        std::fs::remove_dir_all(data.parent().expect("root")).expect("clean up");
    }

    /// Puts everything where a crash in the middle of a change leaves it.
    fn crash(data: &Path, id: i64, file: &Path, old: &str, new: &str, left: &str) {
        let folder = data.join("changes");
        std::fs::create_dir_all(&folder).expect("create");
        if !old.is_empty() {
            std::fs::write(folder.join(format!("{id}.before")), old).expect("write");
        }
        std::fs::write(folder.join(format!("{id}.applying")), new).expect("write");
        std::fs::write(file, left).expect("write");
    }

    #[test]
    fn a_change_cut_off_by_a_crash_is_finished_once() {
        let (queue, (data, server)) = (memory_queue(), folders("crash"));
        let (old, new) = ("a\nb\nc\n", "a\nx\nc\n");
        for (name, left) in [("0", ""), ("1", "a\nx"), ("2", new), ("3", old)] {
            let file = server.join(name);
            std::fs::write(&file, old).expect("write");
            let id = suggested(&queue, &data, &file, Some("b"), "x");
            crash(&data, id, &file, old, new, left);
            let rejected = judge(&queue, &data, id, false);
            if left == old {
                // Nothing had happened yet, so the owner may still say no.
                assert!(rejected.expect("rejects").starts_with("Not saved"));
                assert_eq!(std::fs::read_to_string(&file).expect("read"), old);
                continue;
            }
            assert!(rejected.expect_err("too late").contains("Approve it again"));
            finish_cut_off(&queue, &data);
            finish_cut_off(&queue, &data);
            assert_eq!(std::fs::read_to_string(&file).expect("read"), new);
            let kept = data.join("changes").join(format!("{id}.before"));
            assert_eq!(std::fs::read_to_string(kept).expect("a copy"), old);
        }
        let file = server.join("new");
        let id = suggested(&queue, &data, &file, None, "one\ntwo");
        crash(&data, id, &file, "", "one\ntwo\n", "on");
        finish_cut_off(&queue, &data);
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "one\ntwo\n");

        assert!(waiting(&queue).expect("list").is_empty());
        let log = std::fs::read_to_string(data.join("changes").join("log.md")).expect("the log");
        assert_eq!(log.matches("(suggestion").count(), 4, "{log}");
        assert_eq!(notices::unsent(&queue).expect("list").len(), 4);
        let left = std::fs::read_dir(data.join("changes")).expect("list");
        let left = left.flatten().map(|entry| entry.path());
        assert_eq!(
            left.filter(|p| p.extension().is_some_and(|e| e == "applying"))
                .count(),
            0
        );
        std::fs::remove_dir_all(data.parent().expect("root")).expect("clean up");
    }

    #[test]
    fn a_file_someone_else_changed_after_a_crash_is_left_alone() {
        let (queue, (data, server)) = (memory_queue(), folders("crash-edited"));
        let file = server.join("app.conf");
        std::fs::write(&file, "a\nb\n").expect("write");
        let id = suggested(&queue, &data, &file, Some("b"), "x");
        crash(&data, id, &file, "a\nb\n", "a\nx\n", "repaired by hand\n");
        finish_cut_off(&queue, &data);
        let left = std::fs::read_to_string(&file).expect("read");
        assert_eq!(left, "repaired by hand\n");
        let told = notices::unsent(&queue).expect("list").remove(0).1;
        assert!(told.contains("Please look at it"), "{told}");
        assert!(data.join("changes").join(format!("{id}.applying")).exists());
        std::fs::remove_dir_all(data.parent().expect("root")).expect("clean up");
    }

    #[test]
    fn rejected_and_outdated_changes_touch_nothing() {
        let (queue, (data, server)) = (memory_queue(), folders("reject"));
        let file = server.join("app.conf");
        std::fs::write(&file, "a\nb\n").expect("write");
        let no = suggested(&queue, &data, &file, Some("a"), "x");
        judge(&queue, &data, no, false).expect("rejects");
        let again = suggest_change(&queue, &data, text(&file), Some("a"), "x", "Again.");
        assert!(again.is_err(), "rejected before");

        // Removing one line is not the same as removing another.
        let first = suggested(&queue, &data, &file, Some("a"), "");
        let second = suggested(&queue, &data, &file, Some("b"), "");
        judge(&queue, &data, first, false).expect("rejects");
        std::fs::write(&file, "a\nchanged by hand\n").expect("edit");
        let said = judge(&queue, &data, second, true).expect("answers");
        assert!(said.starts_with("Not saved"), "{said}");
        assert_eq!(
            std::fs::read_to_string(&file).expect("read"),
            "a\nchanged by hand\n"
        );
        assert!(!data.join("changes").join("log.md").exists());
        std::fs::remove_dir_all(data.parent().expect("root")).expect("clean up");
    }

    #[test]
    fn a_file_she_may_not_write_keeps_the_suggestion_waiting() {
        let (queue, (data, server)) = (memory_queue(), folders("denied"));
        let file = server.join("app.conf");
        std::fs::write(&file, "a\n").expect("write");
        let id = suggested(&queue, &data, &file, Some("a"), "b");
        let open = std::fs::metadata(&file).expect("metadata").permissions();
        let mut closed = open.clone();
        closed.set_readonly(true);
        std::fs::set_permissions(&file, closed).expect("close");
        // Root on Linux writes to it all the same, which proves nothing.
        if std::fs::OpenOptions::new().write(true).open(&file).is_err() {
            let error = judge(&queue, &data, id, true).expect_err("denied");
            assert!(error.contains("still waits"), "{error}");
            assert_eq!(waiting(&queue).expect("list").len(), 1);
            assert_eq!(std::fs::read_to_string(&file).expect("read"), "a\n");
        }
        std::fs::set_permissions(&file, open).expect("open");
        judge(&queue, &data, id, true).expect("applies now");
        assert_eq!(std::fs::read_to_string(&file).expect("read"), "b\n");
        std::fs::remove_dir_all(data.parent().expect("root")).expect("clean up");
    }

    #[test]
    fn her_own_files_and_unclear_changes_are_refused() {
        let (data, server) = folders("refuse");
        for (file, content) in [
            (data.join("safe-commands.txt"), "df\n"),
            (server.join("wren.service"), "df\n"),
            (server.join("wren-update.service"), "df\n"),
            (server.join("wren-update.path"), "df\n"),
            (server.join("app.env"), "df\n"),
            (server.join("fine.conf"), "df\n"),
        ] {
            std::fs::write(file, content).expect("write");
        }
        let fine = server.join("fine.conf");
        let refused = |path: &Path, old: Option<&str>, new: &str, why: &str| {
            check(&data, text(path), old, new, why).expect_err("refused")
        };
        assert!(check(&data, text(&fine), Some("df"), "rm", "why").is_ok());

        let sneaky = server.join("..").join("data").join("safe-commands.txt");
        for own in [
            data.join("safe-commands.txt"),
            sneaky,
            server.join("wren.service"),
            server.join("wren-update.service"),
            server.join("wren-update.path"),
        ] {
            let error = refused(&own, Some("df"), "rm", "why");
            assert!(error.contains("part of Wren"), "{error}");
        }
        for own in [
            data.join("new.txt"),
            server.join("wren.service.d").join("more.conf"),
            server.join("wren-update.service.d").join("more.conf"),
        ] {
            std::fs::create_dir_all(own.parent().expect("a folder")).expect("create");
            assert!(refused(&own, None, "x", "why").contains("part of Wren"));
        }
        assert!(refused(&server.join("app.env"), Some("df"), "x", "why").contains("secret"));
        assert!(refused(&fine, Some("df"), "password = hunter2", "why").contains("password"));
        assert!(refused(&fine, Some("df"), "r\u{202e}m", "why").contains("invisible"));
        assert!(refused(&fine, Some("df"), &"x\n".repeat(1500), "why").contains("longer"));
        // Comparing these line by line would take terabytes.
        let huge = "x\n".repeat(1_000_000);
        assert!(refused(&fine, Some(&huge), &huge, "why").contains("longer"));
        assert!(refused(&fine, Some("df"), "x", "").contains("why"));
        assert!(refused(&fine, None, "x", "why").contains("exists already"));
        assert!(refused(&server, Some("df"), "x", "why").contains("regular file"));
        assert!(refused(Path::new("fine.conf"), Some("df"), "x", "why").contains("absolute"));
        std::fs::remove_dir_all(data.parent().expect("root")).expect("clean up");
    }
}
