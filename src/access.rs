//! What the owner allowed her on top of their two lists, by approving a
//! suggestion of hers.
//!
//! She never writes to the lists themselves. An approved suggestion is the
//! permission, for one exact command or for one folder or file, until the
//! owner takes it back.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rusqlite::params;

use crate::agent::tools::{SAFE_COMMANDS, SAFE_FOLDERS, Tools, is_secret_file, plain_words};
use crate::changes::{is_hidden, shown_path};
use crate::jobs::queue::{Queue, db};
use crate::memory::looks_secret;
use crate::notices;
use crate::opening;
use crate::suggestions::{self, Target};

/// Short enough for the owner to see all of it in one message.
const MAX_CHARS: usize = 500;

/// Checks a command she wants to be allowed. Returns it as it will be stored.
pub fn check_command(tools: &Tools, command: &str, why: &str) -> Result<String, String> {
    check_texts(command, why)?;
    let words = plain_words(command)?;
    let Some(name) = words.first() else {
        return Err("the command is empty".to_owned());
    };
    if tools.is_safe(&words) {
        return Err(format!("'{command}' is allowed already. Run it"));
    }
    let command = words.join(" ");
    if tools.presentable(command.clone()) != command {
        return Err("it seems to hold a password or a key, so it cannot be allowed".to_owned());
    }
    if words.iter().any(|word| is_secret_file(Path::new(word))) {
        return Err("it names what looks like a secret or key file".to_owned());
    }
    let program = find_program(name).ok_or_else(|| {
        format!(
            "Wren's own user on the server cannot start a program '{name}', so allowing it would \
             not help. It is probably installed for another user only. If a file tells the same, \
             such as pyproject.toml or package.json for a version, suggest its folder as `path` \
             instead. Otherwise ask the owner to run this themselves and send you the \
             output:\n{command}"
        )
    })?;
    // With her own commands she could approve what she suggests.
    let own = std::env::current_exe().and_then(|own| own.canonicalize());
    if own.is_ok_and(|own| own == program) {
        return Err("she may not run herself".to_owned());
    }
    Ok(command)
}

/// Checks a folder or file she wants to read. Returns its real path, and
/// whether the server has to open it for her first.
pub fn check_path(
    data_dir: &Path,
    tools: &Tools,
    path: &str,
    why: &str,
) -> Result<(String, bool), String> {
    check_texts(path, why)?;
    let asked = Path::new(path);
    if !asked.is_absolute() {
        return Err(format!("'{path}' is not an absolute path"));
    }
    // Before anything that could lead to commands for opening it.
    if is_secret_file(asked) {
        return Err(format!("'{path}' looks like a secret or key file"));
    }
    let is_closed = |error: &std::io::Error| error.kind() == ErrorKind::PermissionDenied;
    let look = |path: &Path| {
        if path.is_dir() {
            std::fs::read_dir(path).map(drop)
        } else if path.is_file() {
            std::fs::File::open(path).map(drop)
        } else {
            Err(std::io::Error::other(
                "it is not a folder or a regular file",
            ))
        }
    };
    let found = asked
        .canonicalize()
        .and_then(|real| look(&real).map(|()| real));
    if found.as_ref().is_err_and(is_closed) {
        // Without double slashes and the like, as root compares it.
        let plain: PathBuf = asked.components().collect();
        if opening::offers(data_dir, &plain) {
            return Ok((shown_path(&plain), true));
        }
    }
    let closed = |error: std::io::Error| match error.kind() {
        ErrorKind::PermissionDenied => match commands_to_open(asked) {
            Some(commands) => format!(
                "the server itself does not let Wren's user open '{path}', so the owner has to \
                 open it there first. Give them these commands exactly as they are, to paste on \
                 the server. Say that they let you read everything in there, so it must hold no \
                 keys, and that they should ask you again afterwards. To do this with one press \
                 next time, they can set up section 12 of docs/DEPLOY.md once:\n{commands}"
            ),
            None => format!(
                "the server itself does not let Wren's user open '{path}'. Suggest only the \
                 project folder or file you need, not a whole home folder"
            ),
        },
        _ => format!("could not open '{path}': {error}"),
    };
    let real = found.map_err(closed)?;
    if tools.may_read(&real) {
        return Err(format!("'{path}' is allowed already. Read it"));
    }
    if is_secret_file(&real) {
        return Err(format!("'{path}' looks like a secret or key file"));
    }
    if real.parent().is_none() {
        return Err("that is the whole server. Suggest only the folder you need".to_owned());
    }
    let data_dir = data_dir
        .canonicalize()
        .map_err(|error| format!("could not find the data folder: {error}"))?;
    if real.starts_with(&data_dir) || data_dir.starts_with(&real) {
        return Err(format!("'{path}' holds Wren's own data"));
    }
    let shown = shown_path(&real);
    if real.to_str().is_none() || shown.chars().any(|c| is_hidden(c) || c.is_control()) {
        return Err(format!("'{path}' has a name that is not plain text"));
    }
    Ok((shown, false))
}

/// What the owner can paste on the server to let her read a folder or file.
/// `None` for a whole home folder, and for names that a shell could misread.
fn commands_to_open(path: &Path) -> Option<String> {
    let plain = |text: &str| {
        text.chars()
            .all(|c| c.is_ascii_alphanumeric() || "/._-+@".contains(c))
    };
    let text = path.to_str().filter(|text| plain(text))?;
    let up = path
        .components()
        .any(|part| part == std::path::Component::ParentDir);
    let parent = path.parent()?;
    if up || opening::is_too_wide(path) {
        return None;
    }
    let user = std::env::var("USER")
        .ok()
        .filter(|user| !user.is_empty() && plain(user))
        .unwrap_or_else(|| "wren".to_owned());
    // The folders on the way there that she cannot pass through yet.
    let mut way: Vec<&str> = parent
        .ancestors()
        .filter(|folder| folder.join(".").metadata().is_err())
        .filter_map(Path::to_str)
        .collect();
    way.reverse();
    let mut commands = Vec::new();
    if !way.is_empty() {
        commands.push(format!("sudo setfacl -m u:{user}:x {}", way.join(" ")));
    }
    // The "d:" part is for files that an update puts there later.
    commands.push(format!(
        "sudo setfacl -R -m u:{user}:rX,d:u:{user}:rX {text}"
    ));
    Some(commands.join("\n"))
}

fn check_texts(what: &str, why: &str) -> Result<(), String> {
    if why.is_empty() {
        return Err("say why, in one sentence".to_owned());
    }
    if what.chars().count() > MAX_CHARS || why.chars().count() > MAX_CHARS {
        return Err(format!("it is longer than {MAX_CHARS} characters"));
    }
    if what.chars().chain(why.chars()).any(is_hidden) {
        return Err("it has invisible characters, which the owner could not see".to_owned());
    }
    if looks_secret(why) {
        return Err("the reason looks like it holds a password or a key".to_owned());
    }
    Ok(())
}

/// The real path of a program, if it is there for her to start.
fn find_program(name: &str) -> Option<PathBuf> {
    let folders: Vec<PathBuf> = if Path::new(name).components().count() > 1 {
        // Joined to an absolute path, the folder does not matter.
        if !Path::new(name).is_absolute() {
            return None;
        }
        vec![PathBuf::new()]
    } else {
        std::env::split_paths(&std::env::var_os("PATH")?).collect()
    };
    folders
        .iter()
        .flat_map(|folder| {
            let program = folder.join(name);
            let with_suffix = format!("{}{}", program.display(), std::env::consts::EXE_SUFFIX);
            [program, PathBuf::from(with_suffix)]
        })
        .filter_map(|program| program.canonicalize().ok())
        .find(|program| is_program(program))
}

fn is_program(path: &Path) -> bool {
    let Ok(about) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    let can_start = std::os::unix::fs::PermissionsExt::mode(&about.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let can_start = true;
    about.is_file() && can_start
}

/// What the owner gets to judge. The second part is ours and not the model's,
/// so it is true whatever the reason says.
pub fn details(target: &Target, why: &str, closed: bool) -> String {
    match target {
        Target::Command(command) => format!(
            "{why}\n\nExactly this, and nothing after it:\n{command}\n\n\
             I could then run it in any job, without asking again. I cannot check that it is \
             harmless, so approve it only if you know that it changes nothing. What it prints \
             goes to your model provider."
        ),
        Target::Path(path) => format!(
            "{why}\n\nThis, and everything below it:\n{path}\n\n\
             I could then read the text files there in any job, except those that look like \
             secrets by name. What I read goes to your model provider.{}",
            if closed {
                "\n\nThe server keeps this closed to me. If you approve, it is opened there for \
                 my user, to read only. Files that look like secrets by name are not, but I \
                 cannot know about keys in other files."
            } else {
                ""
            }
        ),
        _ => why.to_owned(),
    }
}

/// What the owner allowed this way, with the number of each.
pub fn allowed(queue: &Queue) -> Result<Vec<(i64, Target)>, String> {
    let approved = suggestions::approved(queue)?;
    Ok(approved
        .into_iter()
        .filter(|(_, target)| matches!(target, Target::Command(_) | Target::Path(_)))
        .collect())
}

/// The list as text, for the chat and the command line.
pub fn overview(queue: &Queue) -> Result<String, String> {
    let lines: Vec<String> = allowed(queue)?
        .iter()
        .map(|(id, target)| format!("{id}. {}", target.label()))
        .collect();
    let lists = format!("{SAFE_COMMANDS} and {SAFE_FOLDERS} on the server");
    Ok(if lines.is_empty() {
        format!(
            "You have not allowed me anything here yet, so only {lists} count. Ask me for \
             something I may not do, and I suggest what to allow."
        )
    } else {
        format!(
            "You allowed me this, on top of {lists}:\n{}",
            lines.join("\n")
        )
    })
}

/// Takes a permission back, and closes on the server what was opened there
/// for it. Returns whether there was one.
pub fn remove(queue: &Queue, data_dir: &Path, id: i64) -> Result<bool, String> {
    let removing = queue.writing()?;
    let allowed = allowed(queue)?;
    let Some((_, target)) = allowed.iter().find(|(known, _)| *known == id) else {
        return Ok(false);
    };
    // The same path can be there twice, when it had to be opened again.
    removing
        .execute(
            "UPDATE suggestions SET status = 'removed', judged_at = unixepoch()
             WHERE file = ?1 AND status = 'approved'",
            params![target.label()],
        )
        .map_err(db)?;
    if let Target::Path(path) = target {
        for (other, target) in &allowed {
            if let Target::Path(around) = target
                && around != path
                && opening::overlap(path, around)
            {
                opening::reopen_around(queue, *other, around)?;
            }
        }
    }
    removing.commit().map_err(db)?;
    // She does not read it from here on, whatever the server does.
    if let Err(error) = opening::request(queue, data_dir) {
        notices::tell(queue, &format!("I {error}. I try again when I restart."))?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{allowed, check_command, check_path, commands_to_open, overview, remove};
    use crate::agent::load_tools;
    use crate::agent::tools::Tools;
    use crate::jobs::queue::Queue;
    use crate::suggestions::{Target, history, judge, suggest_access, waiting};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wren-access-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).expect("create");
        dir
    }

    fn suggest(queue: &Queue, data: &Path, target: &Target) -> Result<(), String> {
        suggest_access(queue, data, &load_tools(data), target, "To see\nit.")
    }

    #[test]
    fn a_command_runs_only_while_the_owner_allows_it() {
        let dir = temp_dir("command");
        let data = dir.join("data");
        let queue = Queue::open(&crate::database_path(&data)).expect("open");
        let remove = |queue: &Queue, id| remove(queue, &data, id);
        let target = Target::Command("cargo --version".to_owned());
        let runs = |command: &str| load_tools(&data).check(command).is_ok();

        suggest(&queue, &data, &target).expect("suggests");
        assert!(suggest(&queue, &data, &target).is_err(), "waits already");
        assert!(!runs("cargo --version"), "not approved yet");
        let first = waiting(&queue).expect("list").remove(0);
        assert_eq!(first.question(), "Shall I be allowed to run this command?");
        assert!(first.details().starts_with("To see it.\n\n"));
        assert!(first.details().contains("\ncargo --version\n"));
        assert!(!first.is_diff());
        judge(&queue, &data, first.id, false).expect("rejects");
        assert!(!runs("cargo --version"), "rejected");

        // The owner may change their mind.
        suggest(&queue, &data, &target).expect("suggests again");
        let id = waiting(&queue).expect("list").remove(0).id;
        assert!(!remove(&queue, id).expect("not allowed yet"));
        judge(&queue, &data, id, true).expect("approves");
        assert!(runs("cargo --version"));
        assert!(!runs("cargo --version --verbose"), "exactly that");
        assert!(!runs("cargo"), "exactly that");
        let again = suggest(&queue, &data, &target).expect_err("allowed");
        assert!(again.contains("allowed already"), "{again}");
        let list = overview(&queue).expect("list");
        assert!(list.contains("2. command: cargo --version"), "{list}");

        assert!(remove(&queue, id).expect("removes"));
        assert!(!remove(&queue, id).expect("already gone"));
        assert!(!runs("cargo --version"), "taken back");
        assert!(allowed(&queue).expect("list").is_empty());
        let past = history(&queue).expect("history");
        assert!(past.contains("removed   suggestion 2"), "{past}");
        judge(&queue, &data, id, true).expect("an old button");
        assert!(!runs("cargo --version"), "an old button changes nothing");
        drop(queue);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_folder_is_read_only_while_the_owner_allows_it() {
        let dir = temp_dir("folder");
        let (data, open) = (dir.join("data"), dir.join("open"));
        std::fs::create_dir_all(&open).expect("create");
        std::fs::write(open.join("version.txt"), "1.2").expect("write");
        std::fs::write(dir.join("other.txt"), "x").expect("write");
        let queue = Queue::open(&crate::database_path(&data)).expect("open");
        let read = |path: PathBuf| {
            let arguments = serde_json::json!({ "path": path }).to_string();
            load_tools(&data).run("read_file", &arguments)
        };

        let target = Target::Path(open.display().to_string());
        suggest(&queue, &data, &target).expect("suggests");
        assert!(read(open.join("version.txt")).is_err());
        let id = waiting(&queue).expect("list").remove(0).id;
        judge(&queue, &data, id, true).expect("approves");
        assert_eq!(read(open.join("version.txt")).as_deref(), Ok("1.2"));
        assert!(read(dir.join("other.txt")).is_err());
        remove(&queue, &data, id).expect("removes");
        assert!(read(open.join("version.txt")).is_err());
        drop(queue);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn what_makes_no_sense_to_allow_is_refused() {
        let dir = temp_dir("refused");
        let data = dir.join("data");
        std::fs::write(dir.join("site.key"), "x").expect("write");
        let tools = Tools::load(&data, vec!["s3cret-key".to_owned()]);
        let own = std::env::current_exe().expect("a path");
        let own = format!("{} memory approve 1", own.display());
        #[cfg(windows)]
        let own = own.replace('\\', "/");
        for (command, expected) in [
            ("", "empty"),
            ("cargo --version; rm x", "shell syntax"),
            ("no-such-program --version", "cannot start"),
            ("./cargo --version", "cannot start"),
            ("cargo --config=/srv/app/.env", "secret or key file"),
            ("cargo login s3cret-key", "password or a key"),
            ("cargo \u{202e}x", "invisible"),
            (own.as_str(), "may not run herself"),
        ] {
            let error = check_command(&tools, command, "why").expect_err(command);
            assert!(error.contains(expected), "{command}: {error}");
        }
        assert!(check_command(&tools, "cargo --version", "").is_err());

        let root = dir.ancestors().last().expect("a root");
        for (path, expected) in [
            (Path::new("relative"), "absolute"),
            (&dir.join("missing"), "could not open"),
            (&dir.join("site.key"), "secret or key file"),
            (&data, "own data"),
            (&dir, "own data"),
            (root, "whole server"),
        ] {
            let path = path.to_str().expect("text");
            let error = check_path(&data, &tools, path, "why").expect_err(path);
            assert!(error.contains(expected), "{path}: {error}");
        }
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_whole_home_folder_or_an_odd_name_gets_no_commands() {
        for path in [
            "/",
            "/root",
            "/home/me",
            "/srv/a b",
            "/srv/x;id",
            "/srv/x/../y",
        ] {
            assert_eq!(commands_to_open(Path::new(path)), None, "{path}");
        }
    }

    /// Allowing it would change nothing, so the owner has to hear the truth.
    #[cfg(unix)]
    #[test]
    fn a_folder_closed_by_the_server_is_not_suggested() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("closed");
        let closed = dir.join("closed");
        let inside = closed.join("app");
        std::fs::create_dir_all(&inside).expect("create");
        let set = |mode| std::fs::set_permissions(&closed, PermissionsExt::from_mode(mode));
        set(0o000).expect("close");
        // Root can open everything.
        if std::fs::read_dir(&closed).is_err() {
            let tools = Tools::load(&dir.join("data"), Vec::new());
            let (closed, inside) = (closed.to_str().expect("text"), inside.display());
            let ask = |path: &str| {
                check_path(&dir.join("data"), &tools, path, "why").expect_err("closed")
            };
            let error = ask(&inside.to_string());
            // Only the folder that is closed, not those above it.
            assert!(
                error.contains(&format!(":x {closed}\nsudo setfacl -R")),
                "{error}"
            );
            assert!(error.ends_with(&format!(":rX {inside}")), "{error}");
            let error = ask(&format!("{inside}/.env"));
            assert!(!error.contains("setfacl"), "{error}");
        }
        set(0o700).expect("open");
        std::fs::remove_dir_all(&dir).expect("clean up");
    }
}
