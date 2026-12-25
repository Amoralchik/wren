//! Backups: one a day in `<data>/backups`, and the way back.
//!
//! A backup holds the database, what she remembers, her skills, the log of
//! changes and the owner's two lists. It holds no settings, because those have
//! the keys in them, and no job folders: the answers are in the database.
//!
//! It is on the same disk, so it helps against damage and mistakes. The owner
//! copies it elsewhere to be safe from losing the server.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, params};

use crate::agent::tools::{SAFE_COMMANDS, SAFE_FOLDERS};
use crate::daemon;
use crate::jobs::queue::{Queue, create_private_file, db, lock_alone};
use crate::suggestions;

const DATABASE: &str = "wren.db";
/// Folders that are saved and brought back.
const FOLDERS: [&str; 3] = ["memory", "skills", "changes"];
/// Saved too, but only the owner puts them back: she never edits them.
const LISTS: [&str; 2] = [SAFE_COMMANDS, SAFE_FOLDERS];
/// Belongs to the database: new jobs would go on with the work of old ones
/// that had the same number.
const JOBS: &str = "jobs";
const KEPT: usize = 7;
/// Starts the name of a folder with what a restore replaced.
const REPLACED: &str = "replaced-";
const UNFINISHED: &str = "unfinished";

fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("backups")
}

/// The names of all backups, oldest first. A name is the local time.
pub fn list(data_dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder(data_dir))
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().into_string().ok())
                .filter(|name| name.starts_with(|c: char| c.is_ascii_digit()))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn now(queue: &Queue) -> Result<String, String> {
    queue
        .conn
        .query_row(
            "SELECT strftime('%Y-%m-%d-%H%M%S', 'now', 'localtime')",
            [],
            |row| row.get(0),
        )
        .map_err(db)
}

/// Whether there is no backup from today yet.
pub fn is_due(queue: &Queue, data_dir: &Path) -> Result<bool, String> {
    let now = now(queue)?;
    let last = list(data_dir).pop().unwrap_or_default();
    Ok(last.get(..10) != now.get(..10))
}

/// Makes a backup, checks that it can be read, and drops the oldest ones.
/// Returns its name.
pub fn make(queue: &Queue, data_dir: &Path) -> Result<String, String> {
    try_make(queue, data_dir).inspect_err(|_| {
        // Half a backup is of no use, and the disk may be full.
        let _ = std::fs::remove_dir_all(folder(data_dir).join(UNFINISHED));
    })
}

fn try_make(queue: &Queue, data_dir: &Path) -> Result<String, String> {
    let failed = |error: std::io::Error| format!("could not make a backup: {error}");
    let folder = folder(data_dir);
    // Left by a crash.
    let new = folder.join(UNFINISHED);
    if new.exists() {
        std::fs::remove_dir_all(&new).map_err(failed)?;
    }
    std::fs::create_dir_all(&new).map_err(failed)?;
    {
        // Suggestions are carried out under this lock, so no file is copied
        // half changed. Nothing else has to wait for it.
        let _files = suggestions::hold_files(data_dir)?;
        for name in FOLDERS {
            copy(&data_dir.join(name), &new.join(name)).map_err(failed)?;
        }
    }
    for name in LISTS {
        if data_dir.join(name).exists() {
            std::fs::copy(data_dir.join(name), new.join(name)).map_err(failed)?;
        }
    }
    let database = new.join(DATABASE);
    let path = database
        .to_str()
        .ok_or("the data folder has a name that is not plain text")?;
    // SQLite fills an empty file, and leaves its permissions as they are.
    create_private_file(&database).map_err(failed)?;
    // A whole and consistent copy, also while jobs are running.
    queue
        .conn
        .execute("VACUUM INTO ?1", params![path])
        .map_err(db)?;
    check(&database)?;

    let name = now(queue)?;
    std::fs::rename(&new, folder.join(&name)).map_err(failed)?;
    let names = list(data_dir);
    for old in &names[..names.len().saturating_sub(KEPT)] {
        std::fs::remove_dir_all(folder.join(old)).map_err(failed)?;
    }
    Ok(name)
}

/// Whether a database can be read from start to end.
fn check(database: &Path) -> Result<(), String> {
    let broken = |error: &dyn std::fmt::Display| {
        format!(
            "the database in '{}' is broken: {error}",
            database.display()
        )
    };
    let conn = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| broken(&error))?;
    let result: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .map_err(|error| broken(&error))?;
    conn.query_row("SELECT count(*) FROM jobs", [], |_| Ok(()))
        .map_err(|error| broken(&error))?;
    if result == "ok" {
        Ok(())
    } else {
        Err(broken(&result))
    }
}

/// Copies a folder with everything in it. One that is not there is skipped,
/// and so is what is neither a file nor a folder.
fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    if !from.exists() {
        return Ok(());
    }
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let to = to.join(entry.file_name());
        if kind.is_dir() {
            copy(&entry.path(), &to)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

/// Puts a backup in the place of what is there now, which is kept. Returns
/// what happened, for the owner.
pub fn restore(data_dir: &Path, name: &str) -> Result<String, String> {
    // Held to the end, so she does not start in the middle.
    let _lock = daemon::lock(data_dir)
        .map_err(|error| format!("{error}. Stop her first, and close `wren ui`"))?;
    let _alone = lock_alone(&crate::database_path(data_dir))
        .map_err(|error| format!("{error}. Close it first"))?;
    if !list(data_dir).iter().any(|known| known == name) {
        return Err(format!("there is no backup '{name}'"));
    }
    let backup = folder(data_dir).join(name);
    check(&backup.join(DATABASE))?;

    let mut number = 1;
    let aside = loop {
        let aside = folder(data_dir).join(format!("{REPLACED}{number}"));
        if !aside.exists() {
            break aside;
        }
        number += 1;
    };
    let failed = |error: std::io::Error| {
        format!(
            "could not finish: {error}. What was there before is in {}. Try again, or move it back",
            aside.display()
        )
    };
    std::fs::create_dir_all(&aside).map_err(failed)?;
    let wal = [format!("{DATABASE}-wal"), format!("{DATABASE}-shm")];
    let replaced = [DATABASE, &wal[0], &wal[1], JOBS];
    for name in replaced.into_iter().chain(FOLDERS) {
        if data_dir.join(name).exists() {
            std::fs::rename(data_dir.join(name), aside.join(name)).map_err(failed)?;
        }
    }
    for name in FOLDERS {
        copy(&backup.join(name), &data_dir.join(name)).map_err(failed)?;
    }
    std::fs::copy(backup.join(DATABASE), data_dir.join(DATABASE)).map_err(failed)?;
    Ok(format!(
        "Restored the backup {name}. What was there before is in {}; delete it when all is well.\n\
         Your settings and your lists {SAFE_COMMANDS} and {SAFE_FOLDERS} were not touched. \
         The backup has a copy of the lists.",
        aside.display()
    ))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{KEPT, folder, is_due, list, make, restore};
    use crate::jobs::queue::{Kind, Queue};

    fn data(name: &str) -> (Queue, PathBuf) {
        let dir = std::env::temp_dir().join(format!("wren-backup-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let queue = Queue::open(&crate::database_path(&dir)).expect("open");
        (queue, dir)
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().expect("a folder")).expect("create");
        std::fs::write(path, text).expect("write");
    }

    #[test]
    fn a_restored_backup_brings_everything_back() {
        let (queue, dir) = data("restore");
        let fact = dir.join("memory").join("user.md");
        let journal = dir.join("memory").join("journal").join("2026-12.md");
        let progress = dir.join("jobs").join("2").join("progress.json");
        write(&fact, "- old\n");
        write(&journal, "- line\n");
        write(&dir.join("wren.env"), "WREN_API_KEY=k");
        write(&dir.join("safe-commands.txt"), "df\n");
        queue.enqueue("kept", Kind::Ask).expect("enqueue");
        assert_eq!(is_due(&queue, &dir), Ok(true));
        let name = make(&queue, &dir).expect("backup");
        assert_eq!(is_due(&queue, &dir), Ok(false));
        let saved = folder(&dir).join(&name);
        assert!(saved.join("safe-commands.txt").exists());
        assert!(!saved.join("wren.env").exists(), "it holds the keys");

        write(&fact, "- new\n");
        std::fs::remove_file(&journal).expect("remove");
        queue.enqueue("lost", Kind::Ask).expect("enqueue");
        write(&progress, "{}");
        drop(queue);

        // Not while she is at work, and nothing that is not there.
        let lock = crate::daemon::lock(&dir).expect("lock");
        assert!(restore(&dir, &name).expect_err("running").contains("Stop"));
        drop(lock);
        // Nor while a window or a waiting question has the database open: it
        // would go on with the file that was moved away.
        let window = Queue::open(&crate::database_path(&dir)).expect("open");
        let error = restore(&dir, &name).expect_err("in use");
        assert!(error.contains("wren ui"), "{error}");
        assert!(!folder(&dir).join("replaced-1").exists());
        drop(window);
        let alone = super::lock_alone(&crate::database_path(&dir)).expect("lock");
        let error = Queue::open(&crate::database_path(&dir)).err();
        assert!(error.expect("refused").contains("being restored"));
        drop(alone);
        assert!(restore(&dir, "2001-01-01-000000").is_err());
        assert!(restore(&dir, "../jobs").is_err());

        let said = restore(&dir, &name).expect("restores");
        assert!(said.contains("replaced-1"), "{said}");
        let queue = Queue::open(&crate::database_path(&dir)).expect("open");
        assert_eq!(queue.list(9).expect("list").len(), 1);
        assert_eq!(std::fs::read_to_string(&fact).expect("read"), "- old\n");
        assert_eq!(std::fs::read_to_string(&journal).expect("read"), "- line\n");
        assert!(!progress.exists(), "job 2 would go on with another's work");
        let aside = folder(&dir).join("replaced-1");
        let before = std::fs::read_to_string(aside.join("memory").join("user.md"));
        assert_eq!(before.expect("kept"), "- new\n");
        assert_eq!(list(&dir), [name], "what was replaced is no backup");
        drop(queue);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    /// Copying can take long, and every lane writes to the database.
    #[test]
    fn work_on_the_files_does_not_block_the_database() {
        let (queue, dir) = data("files");
        let files = crate::suggestions::hold_files(&dir).expect("lock");
        let other = Queue::open(&crate::database_path(&dir)).expect("open");
        other
            .conn
            .busy_timeout(std::time::Duration::ZERO)
            .expect("set");
        other.enqueue("disk?", Kind::Ask).expect("not blocked");
        drop((queue, other, files));
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_broken_backup_replaces_nothing() {
        let (queue, dir) = data("broken");
        queue.enqueue("kept", Kind::Ask).expect("enqueue");
        let name = make(&queue, &dir).expect("backup");
        write(&folder(&dir).join(&name).join("wren.db"), "not a database");
        drop(queue);
        assert!(
            restore(&dir, &name)
                .expect_err("refused")
                .contains("broken")
        );
        let queue = Queue::open(&crate::database_path(&dir)).expect("open");
        assert_eq!(queue.list(9).expect("list").len(), 1);
        drop(queue);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn only_the_latest_are_kept() {
        let (queue, dir) = data("kept");
        for day in 1..=9 {
            write(&folder(&dir).join(format!("2020-01-0{day}-000000/x")), "");
        }
        write(&folder(&dir).join("unfinished").join("x"), "");
        let name = make(&queue, &dir).expect("backup");
        let names = list(&dir);
        assert_eq!(names.len(), KEPT);
        assert_eq!(names[0], "2020-01-04-000000");
        assert_eq!(names[KEPT - 1], name);
        drop(queue);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }
}
