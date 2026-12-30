//! Opens folders that the server keeps closed to her, once the owner has
//! approved that in the chat.
//!
//! That needs root, which she does not have. She only leaves an empty file.
//! systemd then starts `wren open-approved` as root, outside of her, if the
//! owner set that up. It asks for the approved paths as her user and trusts
//! none of them: it opens only what is inside the folders of
//! `/etc/wren/open-folders.txt`, which only root can write, and only for
//! reading. Files that look like secrets are closed to her on the way.
//!
//! How far a path is, is kept in the `base` of its suggestion.

use std::path::{Component, Path, PathBuf};

use rusqlite::params;

use crate::agent::tools::{entries, is_secret_file};
use crate::agent::truncate;
use crate::changes::shown_path;
use crate::jobs::queue::{Queue, db};
use crate::notices;
use crate::suggestions::PATH_PREFIX;
use crate::update::{DATA_DIR, DATA_FOLDER, PROGRAM, is_watched, run_command};

/// The folders in which the owner lets her ask, one on each line.
const FOLDERS: &str = "/etc/wren/open-folders.txt";
/// `docs/wren-open.path` waits for this file in her data folder.
const REQUEST: &str = "open-requested";
const WAITS_FOR_REQUEST: &str = "wren-open.path";
/// More is hardly what the owner had in mind, and takes long.
const MAX_ENTRIES: usize = 200_000;
/// How many paths one command gets.
const BATCH: usize = 200;
const MAX_ERROR_CHARS: usize = 500;

/// The server keeps it closed, and it is to be opened once approved.
pub const CLOSED: &str = "closed";
/// It was opened for her.
pub const OPEN: &str = "open";
/// It could not be opened, and nothing is left to do.
const FAILED: &str = "failed";
/// It was closed again.
const SHUT: &str = "shut";

/// Where a version is found without starting the program.
pub const VERSIONS: &str = "For a version, list its folder and read what was written when it was \
    installed or released, such as install-stamp.json, version.txt or a _version.py, and \
    pyproject.toml or package.json. A version such as 0.0.0 is a placeholder and never the \
    answer: go on to the next file. When files differ, go by what the installation wrote";

/// Runs a command, or pretends to in the tests.
type Run<'a> = &'a dyn Fn(&[&str]) -> Result<String, String>;

// Her side.

/// Whether an approval would open this path. It is checked again by root.
pub fn offers(data_dir: &Path, path: &Path) -> bool {
    check_name(path).is_ok()
        && named(data_dir)
            .iter()
            .any(|folder| path.starts_with(folder))
}

/// The folders in which an approval opens what she asks for. None when the
/// owner has not set that up.
pub fn named(data_dir: &Path) -> Vec<PathBuf> {
    if is_on(data_dir) {
        folders()
    } else {
        Vec::new()
    }
}

fn is_on(data_dir: &Path) -> bool {
    is_watched(data_dir) && run_command(&["systemctl", "is-active", WAITS_FOR_REQUEST]).is_ok()
}

/// Why an approval cannot open a folder that `named` does not have.
pub fn why_not(data_dir: &Path) -> String {
    if is_on(data_dir) {
        format!("Its folder is not in {FOLDERS}, so an approval in the chat cannot open it")
    } else {
        "Opening folders from the chat is not turned on, on this server. The owner does that \
         once, with section 12 of docs/DEPLOY.md"
            .to_owned()
    }
}

/// Tells the model about these folders. It could not find them by itself.
pub fn for_prompt(data_dir: &Path) -> String {
    describe(&named(data_dir))
}

fn describe(folders: &[PathBuf]) -> String {
    if folders.is_empty() {
        return String::new();
    }
    let list: Vec<String> = folders
        .iter()
        .map(|folder| format!("- {}", shown_path(folder)))
        .collect();
    format!(
        "\n\nThe owner named these folders. When you may not read one of them yet, or something \
         in it, ask for it with `propose_access` and `path`, and their approval opens it, even \
         when the server keeps it closed:\n{}\n\
         When a question is about something that one of them seems to belong to, go by it at once. \
         For anything else, leave them alone: that they are named here does not mean that what \
         you look for is in them. Do not ask the owner for a path or for output. A program of another user cannot be \
         started, but files tell much of the same. {VERSIONS}",
        list.join("\n")
    )
}

/// Asks systemd to carry out what the owner approved or took back.
pub fn request(queue: &Queue, data_dir: &Path) -> Result<(), String> {
    if pending(queue)?.is_empty() {
        return Ok(());
    }
    std::fs::write(data_dir.join(REQUEST), "")
        .map_err(|error| format!("could not ask the server to change what is open to me: {error}"))
}

/// What is left to do, one on each line: first what to close, then what to
/// open. Root reads this.
pub fn pending(queue: &Queue) -> Result<String, String> {
    let mut statement = queue
        .conn
        .prepare(
            "SELECT iif(status = 'removed', 'close', 'open'), id, substr(file, 1 + length(?1))
             FROM suggestions
             WHERE substr(file, 1, length(?1)) = ?1
               AND ((status = 'removed' AND base = ?2) OR (status = 'approved' AND base = ?3))
             ORDER BY status = 'removed' DESC, id",
        )
        .map_err(db)?;
    let lines = statement
        .query_map(params![PATH_PREFIX, OPEN, CLOSED], |row| {
            let (what, id, path): (String, i64, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
            Ok(format!("{what} {id} {path}\n"))
        })
        .map_err(db)?
        .collect::<rusqlite::Result<String>>()
        .map_err(db)?;
    Ok(lines)
}

/// Stores what root did, and tells the owner. `error` is empty when it worked.
pub fn settle(queue: &Queue, what: &str, id: i64, error: &str) -> Result<(), String> {
    let base = match (what, error) {
        (_, error) if !error.is_empty() => FAILED,
        ("close", _) => SHUT,
        _ => OPEN,
    };
    let settling = queue.writing()?;
    let (file, status, ends): (String, String, bool) = settling
        .query_row(
            "UPDATE suggestions SET base = ?2 WHERE id = ?1 AND substr(file, 1, length(?3)) = ?3
             RETURNING file, status, lasts IS NOT NULL",
            params![id, base, PATH_PREFIX],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(db)?;
    let path = file.strip_prefix(PATH_PREFIX).unwrap_or(&file);
    let error = truncate(error, MAX_ERROR_CHARS);
    match (what, error.is_empty()) {
        // Taken back meanwhile, so it is closed again next.
        ("open", true) if status != "approved" => {}
        // It goes on by itself, and the owner gets its answer.
        ("open", true) if queue.waiting_job(id)?.is_some() => {}
        ("open", true) => notices::tell(
            queue,
            &format!("{path} is open to me now. Ask me again, and I will look."),
        )?,
        ("open", false) => {
            notices::tell(queue, &format!("I could not get {path} opened: {error}."))?;
        }
        // The owner chose that it ends, so it is no news.
        (_, true) if ends => {}
        (_, true) => notices::tell(queue, &format!("{path} is closed to me again."))?,
        (_, false) => notices::tell(
            queue,
            &format!(
                "I do not read {path} any more, but it could not be closed to my user on the \
                 server: {error}."
            ),
        )?,
    }
    settling.commit().map_err(db)
}

/// To be called when an opened path is taken back: what overlaps with it and is
/// still allowed has to be opened again after the closing.
pub fn reopen_around(queue: &Queue, id: i64, path: &str) -> Result<(), String> {
    queue
        .conn
        .execute(
            "UPDATE suggestions SET base = ?2 WHERE id = ?1",
            params![id, CLOSED],
        )
        .map(drop)
        .map_err(|error| format!("could not keep '{path}' open: {}", db(error)))
}

pub fn overlap(one: &str, other: &str) -> bool {
    Path::new(one).starts_with(other) || Path::new(other).starts_with(one)
}

// The side of root. Nothing that comes from her is trusted here.

/// Carries out what the owner approved. Run by `docs/wren-open.service`.
pub fn run_as_root() -> Result<(), String> {
    if !cfg!(target_os = "linux") || run_command(&["id", "-u"])? != "0" {
        return Err("only the service wren-open runs this, as root. See docs/DEPLOY.md".to_owned());
    }
    // First, so a request that comes meanwhile starts this again. As her: in
    // a folder that is hers, root could be led somewhere else.
    let request = format!("{DATA_FOLDER}/{REQUEST}");
    as_her(&run_command, &["rm", "-f", "--", &request])?;
    let list = as_her(&run_command, &["env", DATA_DIR, PROGRAM, "to-open"])?;
    let folders = folders();
    for line in list.lines() {
        let mut parts = line.splitn(3, ' ');
        let (Some(what @ ("open" | "close")), Some(id), Some(path)) =
            (parts.next(), parts.next(), parts.next())
        else {
            return Err("her list makes no sense".to_owned());
        };
        let done = if what == "open" {
            open(&run_command, &folders, path)
        } else {
            close(&run_command, &folders, path)
        };
        println!("{what} '{path}': {done:?}");
        let error = done.err().unwrap_or_default();
        as_her(
            &run_command,
            &["env", DATA_DIR, PROGRAM, "opened", what, id, &error],
        )?;
    }
    Ok(())
}

/// Runs a command as her user, with nothing of root's rights.
fn as_her(run: Run, command: &[&str]) -> Result<String, String> {
    let her = [
        "setpriv",
        "--reuid=wren",
        "--regid=wren",
        "--init-groups",
        "--",
    ];
    run(&[&her, command].concat())
}

/// The owner's folders, by their real paths. Without the file there are none.
fn folders() -> Vec<PathBuf> {
    let text = std::fs::read_to_string(FOLDERS).unwrap_or_default();
    entries(&text)
        .map(Path::new)
        .filter(|path| path.is_absolute() && path.parent().is_some())
        // She may be unable to look at it. Root always can.
        .map(|path| path.canonicalize().unwrap_or_else(|_| path.to_owned()))
        .collect()
}

/// Whether a path is too much to open at once: the whole server, a folder
/// right below it, or a whole home folder.
pub fn is_too_wide(path: &Path) -> bool {
    path.parent()
        .is_none_or(|parent| parent.parent().is_none() || parent == Path::new("/home"))
}

/// What can be told about a path without looking at the server.
fn check_name(path: &Path) -> Result<(), String> {
    let up = path.components().any(|part| part == Component::ParentDir);
    if !path.is_absolute() || up || path.to_string_lossy().contains(char::is_control) {
        return Err("it is not a plain, absolute path".to_owned());
    }
    if is_too_wide(path) {
        return Err("it is too much to open at once".to_owned());
    }
    if is_secret_file(path) {
        return Err("it looks like a secret or key file".to_owned());
    }
    let data = Path::new(DATA_FOLDER);
    if path.starts_with(data) || data.starts_with(path) {
        return Err("it holds Wren's own data".to_owned());
    }
    Ok(())
}

fn check(folders: &[PathBuf], path: &str) -> Result<PathBuf, String> {
    check_name(Path::new(path))?;
    let real = Path::new(path)
        .canonicalize()
        .map_err(|error| format!("it could not be found: {error}"))?;
    if shown_path(&real) != path {
        return Err("it leads somewhere else. Ask for the real folder".to_owned());
    }
    if !folders.iter().any(|folder| real.starts_with(folder)) {
        return Err(format!("it is not in a folder of {FOLDERS}"));
    }
    Ok(real)
}

/// Lets her user read a folder with everything in it, or a file.
fn open(run: Run, folders: &[PathBuf], path: &str) -> Result<(), String> {
    let real = check(folders, path)?;
    let found = Found::look(&real)?;
    let opened = [
        // First, or they could be read for a moment.
        ("u:wren:---", &found.secrets),
        ("u:wren:r--", &found.files),
        ("u:wren:r-x", &found.folders),
    ]
    .into_iter()
    .try_for_each(|(rights, paths)| {
        paths
            .chunks(BATCH)
            .try_for_each(|some| set(run, rights, some))
    })
    .and_then(|()| {
        // The way there, from the outside in: only to pass through.
        let mut way: Vec<&Path> = real.ancestors().skip(1).collect();
        way.reverse();
        way.into_iter()
            .filter_map(Path::to_str)
            .filter(|folder| as_her(run, &["test", "-x", folder]).is_err())
            .try_for_each(|folder| {
                // Some are open to everyone, and only this folder kept her out.
                let secrets = secrets_in(folder)?;
                secrets
                    .chunks(BATCH)
                    .try_for_each(|some| set(run, "u:wren:---", some))?;
                set(run, "u:wren:--x", &[folder.to_owned()])
            })
    })
    .and_then(|()| {
        as_her(run, &["test", "-r", path])
            .map(drop)
            .map_err(|_| "her user still cannot read it".to_owned())
    });
    opened.map_err(|error| match shut(run, path) {
        Ok(()) => error,
        Err(again) => format!("{error}, and it may be open in part: {again}"),
    })
}

/// What looks like a secret right in a folder, without what is further down.
fn secrets_in(folder: &str) -> Result<Vec<String>, String> {
    let trouble = |error| format!("could not look at '{folder}': {error}");
    let mut secrets = Vec::new();
    for entry in std::fs::read_dir(folder).map_err(trouble)? {
        let entry = entry.map_err(trouble)?;
        let is_link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
        if !is_link && is_secret_file(Path::new(&entry.file_name())) {
            secrets.extend(entry.path().to_str().map(str::to_owned));
        }
    }
    Ok(secrets)
}

/// Keeps her user out again. That closes everything below it too.
fn close(run: Run, folders: &[PathBuf], path: &str) -> Result<(), String> {
    // Gone, so there is nothing to close.
    if Path::new(path).symlink_metadata().is_err() {
        return Ok(());
    }
    check(folders, path)?;
    shut(run, path)
}

fn shut(run: Run, path: &str) -> Result<(), String> {
    set(run, "u:wren:---", &[path.to_owned()])
}

fn set(run: Run, rights: &str, paths: &[String]) -> Result<(), String> {
    // "-P" leaves out what has become a link since it was looked at.
    let mut command = vec!["setfacl", "-P", "-m", rights, "--"];
    command.extend(paths.iter().map(String::as_str));
    run(&command).map(drop).map_err(|error| {
        // Without the command itself, which can name hundreds of files.
        let said = error.rsplit_once(" failed: ").map_or(&*error, |two| two.1);
        format!("setfacl did not work: {said}")
    })
}

/// What is in a folder. Links are left out: they can lead anywhere.
#[derive(Default)]
struct Found {
    folders: Vec<String>,
    files: Vec<String>,
    /// Folders too. What is in them is not looked at.
    secrets: Vec<String>,
}

impl Found {
    fn look(top: &Path) -> Result<Self, String> {
        let mut found = Self::default();
        let mut left = vec![top.to_owned()];
        let mut seen = 0;
        while let Some(path) = left.pop() {
            seen += 1;
            if seen > MAX_ENTRIES {
                return Err(format!(
                    "it holds more than {MAX_ENTRIES} files. Ask for a smaller part of it"
                ));
            }
            let trouble = |error| format!("could not look at '{}': {error}", path.display());
            let kind = match path.symlink_metadata() {
                Ok(about) => about.file_type(),
                // Something else works in there too.
                Err(error) if error.kind() == std::io::ErrorKind::NotFound && path != top => {
                    continue;
                }
                Err(error) => return Err(trouble(error)),
            };
            let Some(text) = path.to_str().map(str::to_owned) else {
                continue;
            };
            if kind.is_symlink() {
            } else if is_secret_file(&path) {
                found.secrets.push(text);
            } else if kind.is_dir() {
                for entry in std::fs::read_dir(&path).map_err(trouble)? {
                    left.push(entry.map_err(trouble)?.path());
                }
                found.folders.push(text);
            } else if kind.is_file() {
                found.files.push(text);
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    use super::{check_name, close, describe, open, pending, settle};
    use crate::access::remove;
    use crate::changes::shown_path;
    use crate::jobs::queue::Queue;
    use crate::jobs::queue::tests::memory_queue;
    use crate::notices;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wren-opening-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create");
        dir.canonicalize().expect("a real path")
    }

    fn approve(queue: &Queue, path: &str) -> i64 {
        queue
            .conn
            .execute(
                "INSERT INTO suggestions (file, change, base, status)
                 VALUES ('read: ' || ?1, '', 'closed', 'approved')",
                [path],
            )
            .expect("insert");
        queue.conn.last_insert_rowid()
    }

    #[test]
    fn what_is_taken_back_is_closed_and_the_rest_opened_again() {
        let (queue, dir) = (memory_queue(), temp_dir("states"));
        let app = approve(&queue, "/srv/app");
        let inner = approve(&queue, "/srv/app/docs");
        let other = approve(&queue, "/srv/application");
        let left = || pending(&queue).expect("list");
        assert_eq!(
            left(),
            "open 1 /srv/app\nopen 2 /srv/app/docs\nopen 3 /srv/application\n"
        );
        for id in [app, inner, other] {
            settle(&queue, "open", id, "").expect("settles");
        }
        assert_eq!(left(), "");

        assert!(remove(&queue, &dir, app).expect("removes"));
        assert!(dir.join("open-requested").exists());
        assert_eq!(left(), "close 1 /srv/app\nopen 2 /srv/app/docs\n");
        settle(&queue, "close", app, "").expect("settles");
        settle(&queue, "open", inner, "no such folder").expect("settles");
        assert_eq!(left(), "", "a failure is told, and not tried for ever");
        let told = notices::unsent(&queue).expect("list");
        let last = &told.last().expect("a notice").1;
        assert!(last.contains("no such folder"), "{last}");

        // Taken back while root was opening it.
        let late = approve(&queue, "/srv/late");
        remove(&queue, &dir, late).expect("removes");
        settle(&queue, "open", late, "").expect("settles");
        assert_eq!(left(), "close 4 /srv/late\n");
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn the_model_hears_of_the_named_folders_only_when_there_are_some() {
        assert_eq!(describe(&[]), "");
        let said = describe(&[PathBuf::from("/home/me/app")]);
        assert!(said.contains("\n- /home/me/app\n"), "{said}");
        assert!(said.contains("0.0.0 is a placeholder"), "{said}");
    }

    #[test]
    fn some_paths_are_never_opened() {
        for path in [
            "relative",
            "/",
            "/etc",
            "/root",
            "/home/me",
            "/home/me/app/../.ssh",
            "/home/me/.ssh",
            "/srv/app/.env",
            "/var/lib/wren",
            "/var/lib",
            "/srv/a\nopen 1 /etc/x",
        ] {
            assert!(check_name(Path::new(path)).is_err(), "{path}");
        }
        #[cfg(unix)]
        assert_eq!(check_name(Path::new("/home/me/app")), Ok(()));
    }

    #[test]
    fn only_the_owners_folders_are_opened_and_secrets_stay_closed() {
        let dir = temp_dir("open");
        let app = dir.join("mine").join("app");
        std::fs::create_dir_all(app.join("src")).expect("create");
        std::fs::create_dir_all(app.join(".ssh")).expect("create");
        std::fs::create_dir_all(dir.join("mine-not")).expect("create");
        for file in ["src/a.txt", ".env", ".ssh/id"] {
            std::fs::write(app.join(file), "x").expect("write");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc", app.join("link")).expect("link");
        let folders = [dir.join("mine")];
        let ran = RefCell::new(Vec::new());
        let run = |command: &[&str]| {
            ran.borrow_mut().push(command.join(" "));
            Ok(String::new())
        };
        let text = |path: &Path| shown_path(path);

        open(&run, &folders, &text(&app)).expect("opens");
        let commands = ran.take();
        let with = |rights: &str| {
            let found = commands.iter().find(|line| line.contains(rights));
            found.cloned().unwrap_or_default()
        };
        assert!(commands[0].contains("u:wren:---"), "secrets come first");
        let closed = with("u:wren:---");
        assert!(closed.contains(".env") && closed.contains(".ssh"));
        assert!(!commands.join("\n").contains("id "), "not looked into");
        let files = with("u:wren:r--");
        assert!(files.contains("a.txt") && !files.contains(".env"));
        assert!(!commands.join("\n").contains("link"));
        assert!(with("u:wren:r-x").contains("src"));

        for path in [dir.join("mine-not"), dir.join("missing")] {
            assert!(open(&run, &folders, &text(&path)).is_err());
            assert!(open(&run, &[], &text(&path)).is_err());
        }
        #[cfg(unix)]
        assert!(open(&run, &folders, &text(&app.join("link"))).is_err());
        assert!(close(&run, &folders, &text(&dir.join("mine-not"))).is_err());
        assert!(ran.borrow().is_empty(), "nothing was touched");
        close(&run, &folders, &text(&app)).expect("closes");
        assert!(ran.borrow()[0].contains("u:wren:---"));

        // A closed folder on the way: its secrets are closed before she may
        // pass.
        ran.take();
        std::fs::write(dir.join("mine").join(".env"), "x").expect("write");
        let blocked = |command: &[&str]| {
            ran.borrow_mut().push(command.join(" "));
            let is_mine = |path: &&str| Path::new(path).ends_with("mine");
            if command.contains(&"-x") && command.last().is_some_and(is_mine) {
                Err("no".to_owned())
            } else {
                Ok(String::new())
            }
        };
        open(&blocked, &folders, &text(&app)).expect("opens");
        let commands = ran.take();
        let at = |rights: &str, end: &str| {
            let is_it = |line: &String| line.contains(rights) && line.ends_with(end);
            commands.iter().position(is_it).expect(end)
        };
        let secret = Path::new("mine").join(".env").display().to_string();
        assert!(at("u:wren:---", &secret) < at("u:wren:--x", "mine"));

        // What cannot be opened whole is closed.
        ran.take();
        let fails = |command: &[&str]| {
            ran.borrow_mut().push(command.join(" "));
            if command.contains(&"u:wren:r-x") {
                Err("'setfacl' failed: not supported".to_owned())
            } else {
                Ok(String::new())
            }
        };
        let error = open(&fails, &folders, &text(&app)).expect_err("fails");
        assert!(error.contains("not supported"), "{error}");
        assert!(ran.borrow().last().expect("one").contains("u:wren:---"));
        std::fs::remove_dir_all(&dir).expect("clean up");
    }
}
