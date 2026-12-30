//! What the owner allowed her on top of their two lists, by approving a
//! suggestion of hers.
//!
//! She never writes to the lists themselves. An approved suggestion is the
//! permission, for one exact command or for one folder or file, until the
//! owner takes it back.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use rusqlite::params;

use crate::agent;
use crate::agent::tools::{
    SAFE_COMMANDS, SAFE_FOLDERS, Tools, is_secret_file, plain_words, string_argument,
};
use crate::changes::{is_hidden, shown_path};
use crate::jobs::queue::{Queue, db};
use crate::memory::looks_secret;
use crate::notices;
use crate::opening;
use crate::suggestions::{self, Target};

/// What the owner sends to give a permission.
pub const ALLOW_USAGE: &str = "Send me /allow run <command>, such as /allow run git --version, \
    or /allow read <folder or file>, such as /allow read /srv/myapp.";

/// Something that is allowed for a while only is dropped when it was not used
/// for this long.
const UNUSED_SECONDS: i64 = 24 * 60 * 60;

/// How long a permission lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lasts {
    /// For one job, the first that needs it.
    Once,
    /// Until the conversation in Telegram ends.
    Chat,
    Always,
}

impl Lasts {
    /// How it is stored.
    pub fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Once => Some("once"),
            Self::Chat => Some("chat"),
            Self::Always => None,
        }
    }

    fn of(stored: Option<&str>) -> Self {
        match stored {
            None => Self::Always,
            Some("chat") => Self::Chat,
            Some(_) => Self::Once,
        }
    }

    pub fn in_words(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Chat => "for this conversation",
            Self::Always => "always",
        }
    }
}

/// Something that the owner allowed.
#[derive(Debug, Clone, PartialEq)]
pub struct Allowed {
    pub id: i64,
    pub target: Target,
    pub lasts: Lasts,
    /// See `opening`.
    base: Option<String>,
}

/// Short enough for the owner to see all of it in one message.
const MAX_CHARS: usize = 500;

/// Checks a command she wants to be allowed. Returns it as it will be stored.
pub fn check_command(
    data_dir: &Path,
    tools: &Tools,
    command: &str,
    why: &str,
) -> Result<String, String> {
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
    let program = find_program(name).ok_or_else(|| no_program(data_dir, tools, name, &command))?;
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
                "the server itself does not let Wren's user open '{path}'. {}. Or the owner \
                 opens only this one, by pasting the commands below on the server, and asks \
                 again. They let Wren read everything in there, so it must hold no \
                 keys:\n{commands}",
                opening::why_not(data_dir)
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
             While this is allowed, I can run it without asking again. I cannot check that it is \
             harmless, so approve it only if you know that it changes nothing. What it prints \
             goes to your model provider."
        ),
        Target::Path(path) => format!(
            "{why}\n\nThis, and everything below it:\n{path}\n\n\
             While this is allowed, I can read the text files there, except those that look like \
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

/// Why a program cannot be allowed, and what can be instead. For the model
/// and for the owner alike.
fn no_program(data_dir: &Path, tools: &Tools, name: &str, command: &str) -> String {
    let because = format!(
        "Wren's own user on the server cannot start '{name}', so allowing it would not help. It \
         is probably installed for another user only"
    );
    let folders = opening::named(data_dir);
    let Some(folder) = folder_of(name, &folders) else {
        return format!(
            "{because}. {}. Until then, the owner can run it themselves: {command}",
            opening::why_not(data_dir)
        );
    };
    let shown = shown_path(folder);
    if tools.may_read(folder) {
        format!(
            "{because}. Its folder {shown} may be read already: look there now. {}",
            opening::VERSIONS
        )
    } else {
        format!(
            "{because}. Its folder can be read instead, and the files there tell its version. To \
             allow that, the owner sends this line in the chat:\n\
             /allow read {shown}"
        )
    }
}

/// The named folder that a program seems to belong to: `.hermes/app` for
/// `hermes`.
fn folder_of<'a>(program: &str, folders: &'a [PathBuf]) -> Option<&'a PathBuf> {
    let name = Path::new(program).file_stem()?.to_str()?.to_lowercase();
    folders.iter().find(|folder| {
        name.len() >= 3
            && folder.components().any(|part| {
                part.as_os_str()
                    .to_string_lossy()
                    .to_lowercase()
                    .contains(&name)
            })
    })
}

/// After a tool refused something: the line with which the owner can allow
/// it, or why they cannot. `None` when it failed for another reason.
pub fn way_to_allow(data_dir: &Path, tools: &Tools, name: &str, arguments: &str) -> Option<String> {
    let line = match name {
        "shell" => {
            let command = string_argument(arguments, "command").ok()?;
            if tools.is_safe(&plain_words(&command).ok()?) {
                return None;
            }
            check_command(data_dir, tools, &command, "-").map(|command| format!("run {command}"))
        }
        "read_file" => {
            let path = string_argument(arguments, "path").ok()?;
            let real = Path::new(&path).canonicalize();
            if real.is_ok_and(|real| tools.may_read(&real) && std::fs::File::open(real).is_ok()) {
                return None;
            }
            check_path(data_dir, tools, &path, "-").map(|(path, _)| format!("read {path}"))
        }
        _ => return None,
    };
    Some(match line {
        Ok(line) => format!("To allow it, the owner sends this line in the chat:\n/allow {line}"),
        Err(why) => format!("About allowing it: {why}"),
    })
}

/// Carries out `/allow` from the owner: puts the question to them for how
/// long. No model is involved. Returns the answer.
pub fn ask(queue: &Queue, data_dir: &Path, text: &str) -> Result<String, String> {
    // As it may be copied from a message of hers.
    let text = text.trim_matches(|c: char| c == '`' || c.is_whitespace());
    let target = match text.split_once(char::is_whitespace) {
        Some(("run", command)) => Target::Command(command.trim().to_owned()),
        Some(("read", path)) => Target::Path(path.trim().to_owned()),
        _ => return Ok(ALLOW_USAGE.to_owned()),
    };
    // Without what is allowed for a while, which may become for always.
    let tools = agent::load_tools(data_dir);
    let why = "You asked for this with /allow.";
    let asked = suggestions::suggest_access(queue, data_dir, &tools, &target, why);
    Ok(match asked {
        Ok(()) => "For how long? Choose in the next message.".to_owned(),
        Err(error) if error == suggestions::KNOWN => {
            suggestions::send_again(queue, &target)?;
            "I asked you about this before. Here it is again.".to_owned()
        }
        Err(error) => format!("That does not work: {error}"),
    })
}

/// What the model hears when the owner said no.
pub const REFUSED: &str = "The owner said no. Do not ask for it again, or for a way around it. \
    Answer with what you have, and say what you could not check and why.";

/// The owner's answer to what a job asked for, in words for the model. `None`
/// while the job has to wait.
pub fn answer(queue: &Queue, job: i64) -> Result<Option<String>, String> {
    let Some((id, true)) = queue.waits_for(job)? else {
        return Ok(None);
    };
    let (status, base): (String, Option<String>) = queue
        .conn
        .query_row(
            "SELECT status, base FROM suggestions WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(db)?;
    let answer = match status.as_str() {
        "approved" if base.is_none() || base.as_deref() == Some(opening::OPEN) => {
            "The owner allowed it. Use it now, and go on with what they asked."
        }
        "approved" => {
            "The owner allowed it, but the server did not open it. Answer with what you have, \
             and say so."
        }
        "waiting" => {
            "The owner did not answer yet. Do not ask again. Answer with what you have, and say \
             what is missing. They can still press a button above, and then ask you again."
        }
        _ => REFUSED,
    };
    Ok(Some(answer.to_owned()))
}

/// What the owner allowed this way, with the number of each.
pub fn allowed(queue: &Queue) -> Result<Vec<Allowed>, String> {
    select(queue, "s.status = 'approved' ORDER BY s.id", &[])
}

/// What is allowed for a while, and counts for this job.
pub fn allowed_for(queue: &Queue, job: i64) -> Result<Vec<Allowed>, String> {
    // Allowed before the conversation had its first question.
    queue
        .conn
        .execute(
            "UPDATE suggestions SET chat = (SELECT chat FROM jobs WHERE id = ?1)
             WHERE status = 'approved' AND lasts = 'chat' AND chat IS NULL
               AND (SELECT message_id FROM jobs WHERE id = ?1) IS NOT NULL",
            params![job],
        )
        .map_err(db)?;
    select(
        queue,
        "s.status = 'approved'
         AND ((s.lasts = 'once' AND (s.used_by IS NULL OR s.used_by = ?1))
              OR (s.lasts = 'chat' AND s.chat = (SELECT chat FROM jobs WHERE id = ?1)))
         ORDER BY s.id",
        &[&job],
    )
}

fn select(
    queue: &Queue,
    condition: &str,
    values: &[&dyn rusqlite::ToSql],
) -> Result<Vec<Allowed>, String> {
    let mut statement = queue
        .conn
        .prepare(&format!(
            "SELECT s.id, s.file, s.lasts, s.base FROM suggestions s WHERE {condition}"
        ))
        .map_err(db)?;
    let mut found = statement
        .query_map(values, |row| {
            Ok(Allowed {
                id: row.get(0)?,
                target: Target::from_label(row.get_ref(1)?.as_str()?),
                lasts: Lasts::of(row.get::<_, Option<String>>(2)?.as_deref()),
                base: row.get(3)?,
            })
        })
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    found.retain(|one| matches!(one.target, Target::Command(_) | Target::Path(_)));
    Ok(found)
}

/// Gives a one-time permission to a job. Returns whether it could still have
/// it.
pub fn use_once(queue: &Queue, id: i64, job: i64) -> Result<bool, String> {
    let used = queue
        .conn
        .execute(
            "UPDATE suggestions SET used_by = ?2
             WHERE id = ?1 AND status = 'approved' AND (used_by IS NULL OR used_by = ?2)",
            params![id, job],
        )
        .map_err(db)?;
    Ok(used == 1)
}

/// The list as text, for the chat and the command line.
pub fn overview(queue: &Queue) -> Result<String, String> {
    let lines: Vec<String> = allowed(queue)?
        .iter()
        .map(|one| {
            let lasts = one.lasts.in_words();
            format!("{}. {} ({lasts})", one.id, one.target.label())
        })
        .collect();
    let lists = format!("{SAFE_COMMANDS} and {SAFE_FOLDERS} on the server");
    Ok(if lines.is_empty() {
        format!("You have not allowed me anything here yet, so only {lists} count. {ALLOW_USAGE}")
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
    let all = allowed(queue)?;
    let Some(one) = all.iter().find(|one| one.id == id) else {
        return Ok(false);
    };
    // The same can be there twice, when it had to be opened again.
    for same in all.iter().filter(|other| other.target == one.target) {
        end(queue, same)?;
    }
    close(queue, data_dir)?;
    Ok(true)
}

/// Ends the permissions whose job or conversation is over.
pub fn expire(queue: &Queue, data_dir: &Path) -> Result<(), String> {
    let over = select(
        queue,
        "s.status = 'approved' AND s.lasts IS NOT NULL
         AND ((s.used_by IS NULL AND s.chat IS NULL AND s.judged_at < unixepoch() - ?2)
              OR EXISTS (SELECT 1 FROM jobs WHERE id = s.used_by AND status IN ('done', 'failed'))
              OR (s.chat IS NOT NULL AND s.chat IS NOT ?1 AND NOT EXISTS (
                      SELECT 1 FROM jobs WHERE chat = s.chat AND status IN ('queued', 'running', 'asking'))))",
        &[&queue.open_conversation()?, &UNUSED_SECONDS],
    )?;
    if over.is_empty() {
        return Ok(());
    }
    for one in &over {
        end(queue, one)?;
    }
    close(queue, data_dir)
}

fn end(queue: &Queue, one: &Allowed) -> Result<(), String> {
    let ending = queue.writing()?;
    ending
        .execute(
            "UPDATE suggestions SET status = 'removed', judged_at = unixepoch()
             WHERE id = ?1 AND status = 'approved'",
            params![one.id],
        )
        .map_err(db)?;
    if let Target::Path(path) = &one.target
        && one.base.as_deref() == Some(opening::OPEN)
    {
        for other in allowed(queue)? {
            if let Target::Path(around) = &other.target
                && opening::overlap(path, around)
            {
                opening::reopen_around(queue, other.id, around)?;
            }
        }
    }
    ending.commit().map_err(db)
}

fn close(queue: &Queue, data_dir: &Path) -> Result<(), String> {
    // She does not read it from here on, whatever the server does.
    if let Err(error) = opening::request(queue, data_dir) {
        notices::tell(queue, &format!("I {error}. I try again when I restart."))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        REFUSED, allowed, answer, check_command, check_path, commands_to_open, folder_of, overview,
        remove,
    };
    use crate::agent::load_tools;
    use crate::agent::tools::Tools;
    use crate::jobs::queue::tests::memory_queue;
    use crate::jobs::queue::{Kind, Queue};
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
            let error = check_command(&data, &tools, command, "why").expect_err(command);
            assert!(error.contains(expected), "{command}: {error}");
        }
        assert!(check_command(&data, &tools, "cargo --version", "").is_err());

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
    fn a_job_waits_for_an_answer_but_not_forever() {
        let queue = memory_queue();
        let set = |sql: &str| queue.conn.execute_batch(sql).expect("set");
        let id = queue.enqueue("x", Kind::Ask).expect("enqueue");
        set("INSERT INTO suggestions (file, change, base) VALUES ('read: /srv/x', '', 'closed')");
        let goes_on = || {
            queue.wait_for(id, Some(1)).expect("wait");
            queue.set_aside(id).expect("set aside");
            queue.claim_next(Kind::Ask).expect("claim").is_some()
        };
        let said = || answer(&queue, id).expect("answer").unwrap_or_default();

        assert!(!goes_on(), "without an answer");
        assert_eq!(said(), "");
        set("UPDATE jobs SET asked_at = unixepoch() - 6 * 3600");
        assert!(queue.claim_next(Kind::Ask).expect("claim").is_some());
        assert!(said().contains("did not answer yet"));

        // Allowed, but the server has not opened it yet.
        set("UPDATE suggestions SET status = 'approved', judged_at = unixepoch()");
        assert!(!goes_on());
        set("UPDATE suggestions SET judged_at = unixepoch() - 60");
        assert!(goes_on());
        assert!(said().contains("the server did not open it"));
        set("UPDATE suggestions SET judged_at = unixepoch(), base = 'open'");
        assert!(goes_on());
        assert!(said().starts_with("The owner allowed it. "));

        set("UPDATE suggestions SET status = 'rejected'");
        assert!(goes_on());
        assert_eq!(said(), REFUSED);
    }

    #[test]
    fn a_program_is_matched_with_its_named_folder() {
        let folders = ["/srv/shop", "/home/me/.hermes/hermes-agent"].map(PathBuf::from);
        assert_eq!(folder_of("hermes", &folders), Some(&folders[1]));
        assert_eq!(
            folder_of("/home/me/bin/hermes", &folders),
            Some(&folders[1])
        );
        for other in ["git", "sh", "me"] {
            assert_eq!(folder_of(other, &folders), None, "{other}");
        }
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
