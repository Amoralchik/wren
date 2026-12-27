//! Suggested changes to memory, skills and files on the server, and suggested
//! triggers and permissions.
//!
//! A suggestion waits in the database until the owner approves it, in the
//! chat, the UI or on the command line. Every approved one is a git commit in
//! `<data>/memory` or `<data>/skills`, so it can be looked up and undone.
//! Files on the server are not hers to version: see `changes`.

use std::fs::{File as LockFile, TryLockError};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{OptionalExtension, Row, params};

use crate::access::Lasts;
use crate::agent::tools::Tools;
use crate::jobs::queue::{Queue, db};
use crate::jobs::worker::replace;
use crate::memory::{self, File};
use crate::{access, changes, notices, opening, skills, triggers};

const REMEMBERED_ANSWERS: u32 = 20;
const LISTED_ANSWERS: u32 = 20;
/// Why a suggestion was not stored: the owner has it, or said no.
pub const KNOWN: &str = "it was suggested before";
const SKILL_PREFIX: &str = "skills/";
const SERVER_PREFIX: &str = "file:";
const TRIGGER_PREFIX: &str = "trigger: ";
const COMMAND_PREFIX: &str = "command: ";
pub const PATH_PREFIX: &str = "read: ";
/// More than this would pile up when the owner does not answer.
const MAX_WAITING_CHANGES: usize = 3;
const MAX_WAITING_ACCESS: usize = 5;
/// How long to wait for someone else who works on the files.
const FILES_WAIT: Duration = Duration::from_secs(30);

/// What a suggestion changes.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Memory(File),
    /// A skill, by name.
    Skill(String),
    /// A file on the server, by its real path.
    Server(String),
    /// A new trigger, by the command it checks.
    Trigger(String),
    /// Leave to run exactly this command.
    Command(String),
    /// Leave to read this folder or file, by its real path.
    Path(String),
}

impl Target {
    /// How it is stored, and named in lists: `user.md` or `skills/<name>`.
    pub fn label(&self) -> String {
        match self {
            Self::Memory(file) => file.name().to_owned(),
            Self::Skill(name) => format!("{SKILL_PREFIX}{name}"),
            Self::Server(path) => format!("{SERVER_PREFIX}{path}"),
            Self::Trigger(command) => format!("{TRIGGER_PREFIX}{command}"),
            Self::Command(command) => format!("{COMMAND_PREFIX}{command}"),
            Self::Path(path) => format!("{PATH_PREFIX}{path}"),
        }
    }

    pub fn from_label(label: &str) -> Self {
        if let Some(path) = label.strip_prefix(SERVER_PREFIX) {
            return Self::Server(path.to_owned());
        }
        if let Some(command) = label.strip_prefix(TRIGGER_PREFIX) {
            return Self::Trigger(command.to_owned());
        }
        if let Some(command) = label.strip_prefix(COMMAND_PREFIX) {
            return Self::Command(command.to_owned());
        }
        if let Some(path) = label.strip_prefix(PATH_PREFIX) {
            return Self::Path(path.to_owned());
        }
        match label.strip_prefix(SKILL_PREFIX) {
            Some(name) => Self::Skill(name.to_owned()),
            None if label == File::User.name() => Self::Memory(File::User),
            None => Self::Memory(File::Environment),
        }
    }
}

/// A change that waits for the owner's word.
#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub id: i64,
    pub target: Target,
    /// For memory one line per change, `+ new fact` or `- old fact`. For a
    /// skill its whole new text. For a file the new lines. For a trigger the
    /// task. Empty for a permission, where the target says it all.
    pub change: String,
    /// The skill it would replace, as it was when this was suggested, or the
    /// lines of the file. For a trigger what its command returned then. For a
    /// path whether the server has to open it: see `opening`.
    pub base: Option<String>,
    /// The reason, on one line. Memory and skills have none.
    why: Option<String>,
}

impl Suggestion {
    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            target: Target::from_label(row.get_ref(1)?.as_str()?),
            change: row.get(2)?,
            base: row.get(3)?,
            why: row.get(4)?,
        })
    }

    /// Puts it to the owner as a question.
    pub fn question(&self) -> String {
        let (question, about) = match &self.target {
            Target::Skill(name) if self.base.is_some() => {
                ("Shall I change the skill", name.as_str())
            }
            Target::Server(path) if self.base.is_some() => {
                ("Shall I change the file", path.as_str())
            }
            Target::Server(path) => ("Shall I create the file", path.as_str()),
            Target::Trigger(_) => ("Shall I set up", "this trigger"),
            Target::Command(_) => ("Shall I be allowed to run", "this command"),
            Target::Path(_) => ("Shall I be allowed to read", "this"),
            Target::Skill(name) => ("Shall I save these steps as the skill", name.as_str()),
            Target::Memory(file) => {
                let has = |sign: char| self.change.lines().any(|line| line.starts_with(sign));
                let question = match (has('+'), has('-')) {
                    (true, false) => "Shall I remember this about",
                    (false, true) => "Shall I forget this about",
                    _ => "Shall I change what I remember about",
                };
                (question, file.about())
            }
        };
        format!("{question} {about}?")
    }

    /// What would change: the differences, or the whole new text when that is
    /// shorter. So it always fits in one message, and nothing is approved unseen.
    pub fn details(&self) -> String {
        if let Target::Server(_) = self.target {
            let why = self.why.as_deref().unwrap_or_default();
            return changes::details(self.base.as_deref(), &self.change, why);
        }
        if let Target::Command(_) | Target::Path(_) = self.target {
            let closed = self.base.as_deref() == Some(opening::CLOSED);
            return access::details(
                &self.target,
                self.why.as_deref().unwrap_or_default(),
                closed,
            );
        }
        if let Target::Trigger(command) = &self.target {
            let output = self.base.as_deref().unwrap_or_default().trim_end();
            return format!(
                "{}\n\nWhen this returns something new:\n{command}\n\nI do this:\n{}\n\n\
                 I check once a minute, and do it at most {} times a day. It returns now:\n{}",
                self.why.as_deref().unwrap_or_default(),
                self.change,
                triggers::MAX_JOBS_A_DAY,
                if output.is_empty() {
                    "(nothing)"
                } else {
                    output
                }
            );
        }
        match &self.base {
            Some(base) => {
                let diff = skills::diff(base, &self.change);
                if diff.len() < self.change.len() {
                    diff
                } else {
                    self.whole()
                }
            }
            None => self.whole(),
        }
    }

    fn whole(&self) -> String {
        match self.base {
            Some(_) => format!("The whole new text:\n{}", self.change),
            None => self.change.clone(),
        }
    }

    /// Whether it asks for a permission, which can be given for a while.
    pub fn is_access(&self) -> bool {
        matches!(self.target, Target::Command(_) | Target::Path(_))
    }

    /// Whether the lines of `details` are marked `+` and `-`.
    pub fn is_diff(&self) -> bool {
        match self.target {
            Target::Memory(_) | Target::Server(_) => true,
            Target::Skill(_) => self.details() != self.whole(),
            Target::Trigger(_) | Target::Command(_) | Target::Path(_) => false,
        }
    }

    /// One or two lines for the model, so it does not suggest this again.
    pub fn summary(&self) -> String {
        let change = match &self.target {
            Target::Memory(_) | Target::Trigger(_) => self.change.as_str(),
            Target::Skill(_) => self.change.lines().next().unwrap_or_default(),
            Target::Server(_) | Target::Command(_) | Target::Path(_) => {
                self.why.as_deref().unwrap_or_default()
            }
        };
        format!("{}\n{change}", self.target.label())
    }
}

/// Stores a suggestion for the owner to judge. Refuses one that could not be
/// applied, or that was made before and not accepted.
pub fn suggest(
    queue: &Queue,
    data_dir: &Path,
    target: &Target,
    change: &str,
) -> Result<(), String> {
    let base = match target {
        Target::Memory(file) => {
            memory::apply(&file.load(data_dir), change)?;
            None
        }
        Target::Skill(name) => {
            skills::check(data_dir, name, change)?;
            skills::load(data_dir, name)
        }
        Target::Server(_) | Target::Trigger(_) | Target::Command(_) | Target::Path(_) => {
            return Err("it needs a reason".to_owned());
        }
    };
    insert(queue, target, change, base.as_deref(), None)
}

/// Stores a suggested change to a file on the server, after checking it.
/// `old` is `None` for a new file.
pub fn suggest_change(
    queue: &Queue,
    data_dir: &Path,
    path: &str,
    old: Option<&str>,
    new: &str,
    why: &str,
) -> Result<(), String> {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let path = changes::check(data_dir, path, old, new, &why)?;
    let waiting = waiting(queue)?;
    let changes = waiting
        .iter()
        .filter(|suggestion| matches!(suggestion.target, Target::Server(_)));
    if changes.count() >= MAX_WAITING_CHANGES {
        return Err(format!(
            "{MAX_WAITING_CHANGES} changes wait for the owner already. Put this one in your report"
        ));
    }
    insert(queue, &Target::Server(path), new, old, Some(&why))
}

/// Stores a suggested trigger, after trying out its command.
pub fn suggest_trigger(
    queue: &Queue,
    check: triggers::Check,
    command: &str,
    task: &str,
    why: &str,
) -> Result<(), String> {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let task = task.trim();
    let (command, output) = triggers::try_out(check, command, task)?;
    if triggers::exists(queue, &command, task)? {
        return Err("this trigger is on already".to_owned());
    }
    insert(
        queue,
        &Target::Trigger(command),
        task,
        Some(&output),
        Some(&why),
    )
}

/// Stores a request to run one more command, or to read one more folder.
pub fn suggest_access(
    queue: &Queue,
    data_dir: &Path,
    tools: &Tools,
    target: &Target,
    why: &str,
) -> Result<(), String> {
    let (target, closed) = check_access(data_dir, tools, target, why)?;
    store_access(queue, &target, closed, why)
}

/// The same for a job that waits for the answer. Returns the number of the
/// suggestion, or `None` when the owner said no to this job already.
pub fn ask_access(
    queue: &Queue,
    data_dir: &Path,
    tools: &Tools,
    target: &Target,
    why: &str,
    job: i64,
) -> Result<Option<i64>, String> {
    let (target, closed) = check_access(data_dir, tools, target, why)?;
    let refused: bool = queue
        .conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM suggestions WHERE file = ?1 AND status = 'rejected'
                            AND judged_at >= (SELECT created_at FROM jobs WHERE id = ?2))",
            params![target.label(), job],
            |row| row.get(0),
        )
        .map_err(db)?;
    if refused {
        return Ok(None);
    }
    match store_access(queue, &target, closed, why) {
        Err(error) if error == KNOWN => send_again(queue, &target)?,
        stored => stored?,
    }
    queue
        .conn
        .query_row(
            "SELECT max(id) FROM suggestions WHERE file = ?1 AND status = 'waiting'",
            params![target.label()],
            |row| row.get(0),
        )
        .map_err(db)
}

/// Returns the target as it is stored, and whether the server has to open it.
fn check_access(
    data_dir: &Path,
    tools: &Tools,
    target: &Target,
    why: &str,
) -> Result<(Target, bool), String> {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok(match target {
        Target::Command(command) => {
            let command = access::check_command(data_dir, tools, command.trim(), &why)?;
            (Target::Command(command), false)
        }
        Target::Path(path) => {
            let (path, closed) = access::check_path(data_dir, tools, path.trim(), &why)?;
            (Target::Path(path), closed)
        }
        _ => return Err("it is not a command or a path".to_owned()),
    })
}

fn store_access(queue: &Queue, target: &Target, closed: bool, why: &str) -> Result<(), String> {
    let why = why.split_whitespace().collect::<Vec<_>>().join(" ");
    let waiting = waiting(queue)?;
    let requests = waiting
        .iter()
        .filter(|suggestion| matches!(suggestion.target, Target::Command(_) | Target::Path(_)));
    if requests.count() >= MAX_WAITING_ACCESS {
        return Err(format!(
            "{MAX_WAITING_ACCESS} requests wait for the owner already. Name this one in your answer"
        ));
    }
    let base = closed.then_some(opening::CLOSED);
    insert(queue, target, "", base, Some(&why))
}

fn insert(
    queue: &Queue,
    target: &Target,
    change: &str,
    base: Option<&str>,
    why: Option<&str>,
) -> Result<(), String> {
    let label = target.label();
    let known: bool = queue
        .conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM suggestions
             WHERE file = ?1 AND (
                 (change = ?2 AND (?3 OR base IS ?4) AND status IN ('waiting', 'rejected')
                  AND NOT ?5)
                 -- The owner asks for triggers and for what needs a permission, so a
                 -- rejected one may come back.
                 OR (change = ?2 AND ?5 AND status = 'waiting')
                 -- Two texts for one skill would overwrite each other.
                 OR (?3 AND status = 'waiting')))",
            params![
                label,
                change,
                matches!(target, Target::Skill(_)),
                base,
                matches!(
                    target,
                    Target::Trigger(_) | Target::Command(_) | Target::Path(_)
                )
            ],
            |row| row.get(0),
        )
        .map_err(db)?;
    if known {
        return Err(KNOWN.to_owned());
    }
    queue
        .conn
        .execute(
            "INSERT INTO suggestions (file, change, base, why) VALUES (?1, ?2, ?3, ?4)",
            params![label, change, base, why],
        )
        .map_err(db)?;
    Ok(())
}

/// Suggestions the owner has not judged yet, oldest first.
pub fn waiting(queue: &Queue) -> Result<Vec<Suggestion>, String> {
    select(queue, "status = 'waiting' ORDER BY id")
}

/// Those of them that were not sent to the chat yet.
pub fn unsent(queue: &Queue) -> Result<Vec<Suggestion>, String> {
    select(queue, "status = 'waiting' AND sent = 0 ORDER BY id")
}

/// Shows a waiting suggestion to the owner once more.
pub fn send_again(queue: &Queue, target: &Target) -> Result<(), String> {
    queue
        .conn
        .execute(
            "UPDATE suggestions SET sent = 0 WHERE file = ?1 AND status = 'waiting'",
            params![target.label()],
        )
        .map_err(db)?;
    Ok(())
}

/// What was suggested lately and not accepted, so it is not suggested again.
pub fn not_accepted(queue: &Queue) -> Result<Vec<Suggestion>, String> {
    select(
        queue,
        &format!("status <> 'approved' ORDER BY id DESC LIMIT {REMEMBERED_ANSWERS}"),
    )
}

fn select(queue: &Queue, condition: &str) -> Result<Vec<Suggestion>, String> {
    let mut statement = queue
        .conn
        .prepare(&format!(
            "SELECT id, file, change, base, why FROM suggestions WHERE {condition}"
        ))
        .map_err(db)?;
    let suggestions = statement
        .query_map([], Suggestion::from_row)
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    Ok(suggestions)
}

pub fn mark_sent(queue: &Queue, id: i64) -> Result<(), String> {
    queue
        .conn
        .execute("UPDATE suggestions SET sent = 1 WHERE id = ?1", params![id])
        .map_err(db)?;
    Ok(())
}

/// Held while files change or are copied, so the chat, the UI, the command
/// line and a backup cannot work on them at the same time. This is not the
/// lock of the database: copying and git take a while, and all her other work
/// would have to wait for them.
pub fn hold_files(data_dir: &Path) -> Result<LockFile, String> {
    let path = data_dir.join("files.lock");
    let failed = |error: std::io::Error| format!("could not lock '{}': {error}", path.display());
    let file = LockFile::open(&path)
        .or_else(|_| LockFile::create(&path))
        .map_err(failed)?;
    let deadline = Instant::now() + FILES_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(TryLockError::WouldBlock) => {
                return Err("her files are in use by a backup or another change".to_owned());
            }
            Err(TryLockError::Error(error)) => return Err(failed(error)),
        }
    }
}

/// Carries out the owner's word on a suggestion. Returns what happened, in
/// words for the owner.
pub fn judge(queue: &Queue, data_dir: &Path, id: i64, approve: bool) -> Result<String, String> {
    judge_for(queue, data_dir, id, approve.then_some(Lasts::Always))
}

/// The same, with how long a permission lasts. `None` rejects.
pub fn judge_for(
    queue: &Queue,
    data_dir: &Path,
    id: i64,
    approved: Option<Lasts>,
) -> Result<String, String> {
    let approve = approved.is_some();
    let lasts = approved.unwrap_or(Lasts::Always);
    // Held to the end. When storing the answer fails after the file changed,
    // the suggestion still waits, and approving it again finds the change done.
    let _files = hold_files(data_dir)?;
    let found = queue
        .conn
        .query_row(
            "SELECT id, file, change, base, why, status FROM suggestions WHERE id = ?1",
            params![id],
            |row| Ok((Suggestion::from_row(row)?, row.get::<_, String>(5)?)),
        )
        .optional()
        .map_err(db)?;
    let Some((suggestion, status)) = found else {
        return Err(format!("there is no suggestion {id}"));
    };
    if status != "waiting" {
        return Ok(format!("Suggestion {id} was already {status}."));
    }

    // The job that asked goes on by itself.
    let job = queue.waiting_job(id)?;
    let (status, said) = if approve {
        let done = match &suggestion.target {
            Target::Trigger(command) => {
                triggers::add(queue, command, &suggestion.change).map_err(Refused::Trouble)
            }
            Target::Server(_) => changes::apply(queue, data_dir, &suggestion),
            // Being approved is all it takes: see `access`.
            Target::Command(_) | Target::Path(_) if job.is_some() => Ok(format!(
                "Allowed, {}. I go on now. /allowed shows all of it, and /disallow {id} takes \
                 this back.",
                lasts.in_words()
            )),
            Target::Path(_) if suggestion.base.as_deref() == Some(opening::CLOSED) => Ok(format!(
                "Allowed, {}. The server opens it now, and I tell you when that is done. \
                     /allowed shows all of it, and /disallow {id} takes this back.",
                lasts.in_words()
            )),
            Target::Command(_) | Target::Path(_) => Ok(format!(
                "Allowed, {}. Ask me again, and I will use it. /allowed shows all of it, and \
                 /disallow {id} takes this back.",
                lasts.in_words()
            )),
            Target::Memory(_) | Target::Skill(_) => save(data_dir, &suggestion),
        };
        match done {
            Ok(said) => ("approved", said),
            Err(Refused::Stale(why)) => ("dropped", format!("Not saved: {why}.")),
            Err(Refused::Trouble(why)) => return Err(why),
        }
    } else {
        changes::check_reject(data_dir, &suggestion)?;
        let said = match suggestion.target {
            Target::Trigger(_) => "Not set up. Ask me again if you want it changed.",
            Target::Command(_) | Target::Path(_) if job.is_some() => {
                "Not allowed. I answer without it."
            }
            Target::Command(_) | Target::Path(_) => "Not allowed.",
            _ => "Not saved. I will not suggest it again.",
        };
        ("rejected", said.to_owned())
    };
    let kept = lasts.as_str().filter(|_| approve && suggestion.is_access());
    // It is for the job that asked, also when the owner started a new
    // conversation meanwhile.
    let (chat, used_by) = match (lasts, job) {
        _ if kept.is_none() => (None, None),
        (Lasts::Chat, Some((_, chat))) => (chat, None),
        (Lasts::Chat, None) => (queue.open_conversation()?, None),
        (Lasts::Once, job) => (None, job.map(|(id, _)| id)),
        (Lasts::Always, _) => (None, None),
    };
    queue
        .conn
        .execute(
            "UPDATE suggestions SET status = ?2, judged_at = unixepoch(), lasts = ?3, chat = ?4,
                    used_by = ?5
             WHERE id = ?1",
            params![id, status, kept, chat, used_by],
        )
        .map_err(db)?;
    // Only now, since root looks up what is approved. A failure is made up for
    // at the next start.
    if status == "approved"
        && let Err(error) = opening::request(queue, data_dir)
    {
        return Ok(format!("{said} But I {error}."));
    }
    // The text of a dropped change stays for the owner to compare.
    if status != "dropped" {
        changes::settled(data_dir, id);
    }
    Ok(said)
}

/// Finishes the changes to files that a crash cut off. The owner has approved
/// them already. Call once at startup.
pub fn finish_cut_off(queue: &Queue, data_dir: &Path) {
    let finished = waiting(queue).and_then(|all| {
        for suggestion in all {
            if !changes::is_cut_off(data_dir, &suggestion) {
                continue;
            }
            let said = judge(queue, data_dir, suggestion.id, true).unwrap_or_else(|error| error);
            let text = format!(
                "I was cut off while carrying out suggestion {}, a change you approved. \
                 I tried again now: {said}",
                suggestion.id
            );
            eprintln!("{text}");
            notices::tell_once(queue, &format!("change {}", suggestion.id), &text)?;
        }
        Ok(())
    });
    if let Err(error) = finished {
        eprintln!("wren: could not look for changes that were cut off: {error}");
    }
}

/// The owner's latest answers, newest first, with the time of each.
pub fn history(queue: &Queue) -> Result<String, String> {
    let mut statement = queue
        .conn
        .prepare(
            "SELECT id, status, file,
                    coalesce(datetime(judged_at, 'unixepoch', 'localtime'), 'time not recorded')
             FROM suggestions WHERE status <> 'waiting'
             ORDER BY coalesce(judged_at, 0) DESC, id DESC LIMIT ?1",
        )
        .map_err(db)?;
    let lines = statement
        .query_map(params![LISTED_ANSWERS], |row| {
            let (id, status, label): (i64, String, String) =
                (row.get(0)?, row.get(1)?, row.get(2)?);
            let at: String = row.get(3)?;
            let label = label.strip_prefix(SERVER_PREFIX).unwrap_or(&label);
            Ok(format!("{at}  {status:<8}  suggestion {id}: {label}"))
        })
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    if lines.is_empty() {
        return Ok("You have not judged any suggestion yet.".to_owned());
    }
    Ok(lines.join("\n"))
}

pub enum Refused {
    /// Things have changed, so the suggestion makes no sense any more.
    Stale(String),
    /// Worth another try, such as a full disk.
    Trouble(String),
}

fn save(data_dir: &Path, suggestion: &Suggestion) -> Result<String, Refused> {
    let (path, text) = match &suggestion.target {
        // Already there when a crash came right after saving it.
        Target::Memory(file) if memory::has(&file.load(data_dir), &suggestion.change) => {
            (file.path(data_dir), file.load(data_dir))
        }
        Target::Memory(file) => (
            file.path(data_dir),
            memory::apply(&file.load(data_dir), &suggestion.change).map_err(Refused::Stale)?,
        ),
        Target::Skill(name)
            if skills::load(data_dir, name).as_ref() == Some(&suggestion.change) =>
        {
            (skills::path(data_dir, name), suggestion.change.clone())
        }
        Target::Skill(name) => {
            if skills::load(data_dir, name) != suggestion.base {
                return Err(Refused::Stale("the skill was changed since".to_owned()));
            }
            skills::check(data_dir, name, &suggestion.change).map_err(Refused::Stale)?;
            (skills::path(data_dir, name), suggestion.change.clone())
        }
        Target::Server(_) | Target::Trigger(_) | Target::Command(_) | Target::Path(_) => {
            return Err(Refused::Stale("it is not hers to save".to_owned()));
        }
    };
    let label = suggestion.target.label();
    // Keeps what the owner changed by hand apart from her change.
    let by_hand = commit(data_dir, &suggestion.target, "Edited by hand");
    replace(&path, &text)
        .map_err(|error| Refused::Trouble(format!("could not save {label}: {error}")))?;
    let message = format!("{label}: suggestion {}", suggestion.id);
    let committed = by_hand.and_then(|()| commit(data_dir, &suggestion.target, &message));
    Ok(match committed {
        Ok(()) => "Saved. I will use it from the next job on.".to_owned(),
        Err(error) => format!("Saved, but without a git commit to go back to: {error}"),
    })
}

/// Removes a skill, for the owner. Returns whether there was one.
pub fn remove_skill(data_dir: &Path, name: &str) -> Result<bool, String> {
    if skills::load(data_dir, name).is_none() {
        return Ok(false);
    }
    let _files = hold_files(data_dir)?;
    if skills::load(data_dir, name).is_none() {
        return Ok(false);
    }
    let target = Target::Skill(name.to_owned());
    // The last version stays in the history. Without it, nothing is deleted.
    commit(data_dir, &target, "Edited by hand")?;
    std::fs::remove_file(skills::path(data_dir, name))
        .map_err(|error| format!("could not remove '{name}': {error}"))?;
    // Goes only when it is empty, so files the owner put there are safe.
    let _ = std::fs::remove_dir(skills::folder(data_dir).join(name));
    commit(data_dir, &target, &format!("{}: removed", target.label()))?;
    Ok(true)
}

/// Commits what changed in memory or in the skills. The journal is left out:
/// it grows with every job and is never edited.
fn commit(data_dir: &Path, target: &Target, message: &str) -> Result<(), String> {
    let (folder, files) = match target {
        Target::Memory(_) => {
            let folder = memory::folder(data_dir);
            let mut files: Vec<&str> = File::ALL.into_iter().map(File::name).collect();
            files.retain(|name| folder.join(name).exists());
            (folder, files)
        }
        Target::Skill(_) => (skills::folder(data_dir), vec!["."]),
        Target::Server(_) | Target::Trigger(_) | Target::Command(_) | Target::Path(_) => {
            return Ok(());
        }
    };
    std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    // Checked here, since git would otherwise use a repository further up.
    if !folder.join(".git").exists() {
        git(&folder, &["init", "--quiet"])?;
    }
    if files.is_empty() {
        return Ok(());
    }
    git(
        &folder,
        &[&["add", "--all", "--"], files.as_slice()].concat(),
    )?;
    if git(&folder, &["diff", "--cached", "--quiet"]).is_ok() {
        return Ok(());
    }
    git(&folder, &["commit", "--quiet", "--message", message])
}

fn git(folder: &Path, arguments: &[&str]) -> Result<(), String> {
    let output = Command::new("git")
        .current_dir(folder)
        // The owner's own git setup must not get in the way here.
        .args(["-c", "user.name=Wren", "-c", "user.email=wren@localhost"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=.no-hooks",
        ])
        .args(["-c", "core.autocrlf=false"])
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("could not run git: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "git {} failed: {}",
        arguments[0],
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// What waits for an answer, as text. Empty when nothing does.
pub fn overview(queue: &Queue) -> Result<String, String> {
    let parts: Vec<String> = waiting(queue)?
        .iter()
        .map(|suggestion| {
            format!(
                "Suggestion {}: {}\n{}",
                suggestion.id,
                suggestion.question(),
                suggestion.details().trim_end()
            )
        })
        .collect();
    Ok(parts.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::{
        Target, history, judge, not_accepted, remove_skill, suggest, suggest_trigger, waiting,
    };
    use crate::jobs::queue::Queue;
    use crate::jobs::queue::tests::memory_queue;
    use crate::memory::{File, for_prompt};
    use crate::skills;
    use crate::triggers;

    const USER: Target = Target::Memory(File::User);

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wren-suggest-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create");
        dir
    }

    /// Suggests a change and returns the ID it got.
    fn suggested(queue: &Queue, dir: &Path, change: &str) -> i64 {
        suggest(queue, dir, &USER, change).expect("suggests");
        waiting(queue).expect("list").last().expect("one").id
    }

    fn commits(dir: &Path, folder: &str) -> Vec<String> {
        let log = Command::new("git")
            .current_dir(dir.join(folder))
            .args(["log", "--format=%s"])
            .output()
            .expect("git runs");
        String::from_utf8_lossy(&log.stdout)
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn only_an_approved_fact_is_saved_and_committed() {
        let (queue, dir) = (memory_queue(), temp_dir("judge"));
        let yes = suggested(&queue, &dir, "+ Lives in Springfield");
        let no = suggested(&queue, &dir, "+ Hates mornings");
        assert_eq!(for_prompt(&dir), "");

        judge(&queue, &dir, no, false).expect("rejects");
        judge(&queue, &dir, yes, true).expect("approves");
        assert_eq!(File::User.load(&dir), "- Lives in Springfield\n");
        assert!(for_prompt(&dir).contains("- Lives in Springfield"));
        assert_eq!(commits(&dir, "memory"), ["user.md: suggestion 1"]);

        // A second word on it changes nothing, and neither is asked again.
        let again = judge(&queue, &dir, no, true).expect("answers");
        assert!(again.contains("already rejected"), "{again}");
        assert!(suggest(&queue, &dir, &USER, "+ Hates mornings").is_err());
        assert_eq!(not_accepted(&queue).expect("list").len(), 1);
        assert!(judge(&queue, &dir, 99, true).is_err());

        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_trigger_is_shown_whole_and_on_only_after_approval() {
        let queue = memory_queue();
        let dir = temp_dir("trigger");
        std::fs::create_dir_all(&dir).expect("create");
        let suggest = || {
            let check = |_: &str| Ok("aaa refs/heads/main\n".to_owned());
            suggest_trigger(
                &queue,
                &check,
                "git ls-remote",
                "write a note",
                "On a merge.",
            )
        };
        suggest().expect("suggests");
        assert!(suggest().is_err(), "waits already");
        let suggestion = waiting(&queue).expect("list").remove(0);
        assert_eq!(suggestion.question(), "Shall I set up this trigger?");
        let details = suggestion.details();
        for part in [
            "git ls-remote",
            "write a note",
            "On a merge.",
            "aaa refs/heads/main",
        ] {
            assert!(details.contains(part), "{details}");
        }
        assert!(!suggestion.is_diff());
        let on = || triggers::exists(&queue, "git ls-remote", "write a note").expect("exists");

        judge(&queue, &dir, suggestion.id, false).expect("rejects");
        assert!(!on());
        suggest().expect("asked for again");
        judge(&queue, &dir, suggestion.id + 1, true).expect("approves");
        assert!(on());
        assert!(suggest().is_err(), "on already");
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_fact_saved_right_before_a_crash_is_not_refused() {
        let (queue, dir) = (memory_queue(), temp_dir("crash"));
        let id = suggested(&queue, &dir, "+ Lives in Springfield");
        std::fs::create_dir_all(dir.join("memory")).expect("create");
        std::fs::write(File::User.path(&dir), "- Lives in Springfield\n").expect("write");
        assert_eq!(
            history(&queue).expect("history"),
            "You have not judged any suggestion yet."
        );
        let said = judge(&queue, &dir, id, true).expect("judges");
        assert!(said.starts_with("Saved"), "{said}");
        assert_eq!(File::User.load(&dir), "- Lives in Springfield\n");
        let line = history(&queue).expect("history");
        assert!(line.contains("approved  suggestion 1: user.md"), "{line}");
        assert!(!line.contains("not recorded"), "{line}");
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn edits_by_hand_are_kept_apart_and_outdated_suggestions_dropped() {
        let (queue, dir) = (memory_queue(), temp_dir("hand"));
        let first = suggested(&queue, &dir, "+ Lives in Shelbyville");
        judge(&queue, &dir, first, true).expect("approves");
        let outdated = suggested(
            &queue,
            &dir,
            "- Lives in Shelbyville\n+ Lives in Springfield",
        );
        let fine = suggested(&queue, &dir, "+ Speaks French");

        std::fs::write(File::User.path(&dir), "- Lives in Paris\n").expect("edit");
        let said = judge(&queue, &dir, outdated, true).expect("answers");
        assert!(said.starts_with("Not saved"), "{said}");
        judge(&queue, &dir, fine, true).expect("approves");
        assert_eq!(File::User.load(&dir), "- Lives in Paris\n- Speaks French\n");
        assert_eq!(
            commits(&dir, "memory"),
            [
                "user.md: suggestion 3",
                "Edited by hand",
                "user.md: suggestion 1"
            ]
        );
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_skill_is_saved_changed_and_removed_on_the_owners_word_only() {
        let (queue, dir) = (memory_queue(), temp_dir("skill"));
        let backups = Target::Skill("check-backups".to_owned());
        let first = "When: asked about backups\n1. ls /srv/backups\n";
        suggest(&queue, &dir, &backups, first).expect("suggests");
        // One at a time per skill, or the second would undo the first.
        assert!(suggest(&queue, &dir, &backups, "When: x\n1. y\n").is_err());
        let new = waiting(&queue).expect("list").remove(0);
        assert!(new.question().contains("save these steps"));
        assert_eq!(new.details(), first);
        assert!(!new.is_diff());
        assert_eq!(skills::load(&dir, "check-backups"), None);
        judge(&queue, &dir, new.id, true).expect("approves");
        assert_eq!(skills::load(&dir, "check-backups").as_deref(), Some(first));

        let second = "When: asked about backups\n1. ls -l /srv/backups\n";
        suggest(&queue, &dir, &backups, second).expect("suggests");
        let change = waiting(&queue).expect("list").remove(0);
        assert!(change.question().contains("change the skill"));
        assert!(change.is_diff());
        assert_eq!(
            change.details(),
            "- 1. ls /srv/backups\n+ 1. ls -l /srv/backups"
        );
        // The owner edits the file before answering: their text wins.
        let by_hand = "When: asked about backups\n1. my own way\n";
        std::fs::write(skills::path(&dir, "check-backups"), by_hand).expect("edit");
        let said = judge(&queue, &dir, change.id, true).expect("answers");
        assert!(said.starts_with("Not saved"), "{said}");
        assert_eq!(
            skills::load(&dir, "check-backups").as_deref(),
            Some(by_hand)
        );

        assert!(remove_skill(&dir, "check-backups").expect("removes"));
        assert!(!remove_skill(&dir, "check-backups").expect("already gone"));
        assert!(skills::list(&dir).is_empty());
        assert_eq!(
            commits(&dir, "skills"),
            [
                "skills/check-backups: removed",
                "Edited by hand",
                "skills/check-backups: suggestion 1"
            ]
        );
        std::fs::remove_dir_all(&dir).expect("clean up");
    }
}
