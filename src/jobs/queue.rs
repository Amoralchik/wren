//! The job queue: one `SQLite` table.
//!
//! A job moves `queued` -> `running` -> `done` or `failed`. A job found
//! `running` when the daemon starts was cut off by a restart, so it goes back
//! to `queued`, up to `MAX_ATTEMPTS` times. One that needs a permission is
//! `asking` until the owner answers, and then goes on as `running`.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};

use crate::agent::agent_loop::Outcome;
use crate::review;

#[cfg(test)]
pub const QUEUED: &str = "queued";
pub const RUNNING: &str = "running";
pub const ASKING: &str = "asking";
pub const DONE: &str = "done";
pub const FAILED: &str = "failed";

/// A job that keeps getting cut off is given up on after this many starts.
const MAX_ATTEMPTS: u32 = 3;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS jobs (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    request     TEXT    NOT NULL,
    status      TEXT    NOT NULL DEFAULT 'queued',
    answer      TEXT,
    note        TEXT,
    turns       INTEGER,
    cost_usd    REAL,
    attempts    INTEGER NOT NULL DEFAULT 0,
    created_at  INTEGER NOT NULL DEFAULT (unixepoch()),
    started_at  INTEGER,
    finished_at INTEGER
);";

/// What changed after phase 2, in order. `PRAGMA user_version` counts how
/// many of them a database already has.
const UPGRADES: [&str; 16] = [
    // Jobs that came in as a Telegram message.
    "ALTER TABLE jobs ADD COLUMN message_id INTEGER;
     ALTER TABLE jobs ADD COLUMN delivered_at INTEGER;",
    // Jobs that belong to a chat in `wren ui`: the ID of the chat's first job.
    "ALTER TABLE jobs ADD COLUMN chat INTEGER;
     CREATE INDEX jobs_by_chat ON jobs (chat);",
    // Long jobs, which run beside the quick questions.
    "ALTER TABLE jobs ADD COLUMN kind TEXT NOT NULL DEFAULT 'ask';",
    // Watches, and the jobs that check them. A silent job has no news.
    "CREATE TABLE watches (
         id             INTEGER PRIMARY KEY AUTOINCREMENT,
         request        TEXT    NOT NULL,
         schedule       TEXT    NOT NULL,
         state          TEXT,
         failures       INTEGER NOT NULL DEFAULT 0,
         checked_minute INTEGER NOT NULL,
         created_at     INTEGER NOT NULL DEFAULT (unixepoch())
     );
     ALTER TABLE jobs ADD COLUMN watch_id INTEGER;
     ALTER TABLE jobs ADD COLUMN silent INTEGER NOT NULL DEFAULT 0;
     CREATE INDEX jobs_by_watch ON jobs (watch_id);",
    // Changes to memory that wait for the owner. Jobs from before there was
    // any memory are not looked back on.
    "CREATE TABLE suggestions (
         id     INTEGER PRIMARY KEY AUTOINCREMENT,
         file   TEXT    NOT NULL,
         change TEXT    NOT NULL,
         status TEXT    NOT NULL DEFAULT 'waiting',
         sent   INTEGER NOT NULL DEFAULT 0
     );
     ALTER TABLE jobs ADD COLUMN reflected INTEGER NOT NULL DEFAULT 0;
     UPDATE jobs SET reflected = 1;",
    // Skills: the text a suggestion would replace.
    "ALTER TABLE suggestions ADD COLUMN base TEXT;",
    // Reviews: the reason for a change to the server, and up to which local
    // minute reviews are dealt with.
    "ALTER TABLE suggestions ADD COLUMN why TEXT;
     CREATE TABLE review (checked_minute INTEGER NOT NULL);
     INSERT INTO review VALUES (CAST(strftime('%s', 'now', 'localtime') AS INTEGER) / 60);",
    // What model calls cost, starting with what the jobs still know. The
    // source is the watch of a check, and otherwise the job.
    "CREATE TABLE spending (
         day      TEXT    NOT NULL,
         kind     TEXT    NOT NULL,
         source   INTEGER NOT NULL,
         cost_usd REAL    NOT NULL,
         calls    INTEGER NOT NULL,
         unpriced INTEGER NOT NULL,
         PRIMARY KEY (day, kind, source)
     );
     INSERT INTO spending
         SELECT date(coalesce(finished_at, created_at), 'unixepoch', 'localtime'), kind,
                coalesce(watch_id, id), sum(cost_usd), sum(coalesce(turns, 0)), 0
         FROM jobs WHERE cost_usd IS NOT NULL GROUP BY 1, 2, 3;
     CREATE TABLE spending_news (key TEXT PRIMARY KEY);",
    // When the owner judged a suggestion, and what they still have to hear.
    "ALTER TABLE suggestions ADD COLUMN judged_at INTEGER;
     CREATE TABLE notices (
         key  TEXT    PRIMARY KEY,
         text TEXT    NOT NULL,
         sent INTEGER NOT NULL DEFAULT 0
     );",
    // Watches: since when there is a problem and when the owner last heard of
    // it, and what the model last looked at, with the local day it did.
    "ALTER TABLE watches ADD COLUMN problem_since INTEGER;
     ALTER TABLE watches ADD COLUMN reminded_at INTEGER;
     ALTER TABLE watches ADD COLUMN looks TEXT;
     ALTER TABLE watches ADD COLUMN looked_day TEXT;",
    // Reviews that nobody asked for, which can wait for new money.
    "ALTER TABLE jobs ADD COLUMN scheduled INTEGER NOT NULL DEFAULT 0;",
    // Conversations in Telegram: the message a question replies to, and the
    // last job before the owner asked for a new conversation.
    "ALTER TABLE jobs ADD COLUMN quoted TEXT;
     CREATE TABLE conversation (starts_after INTEGER NOT NULL);
     INSERT INTO conversation VALUES (0);",
    // Triggers, and the jobs they start, each with what happened.
    "CREATE TABLE triggers (
         id            INTEGER PRIMARY KEY AUTOINCREMENT,
         command       TEXT    NOT NULL,
         task          TEXT    NOT NULL,
         seen          TEXT,
         checked_at    INTEGER NOT NULL DEFAULT 0,
         failing_since INTEGER,
         told_failing  INTEGER NOT NULL DEFAULT 0,
         created_at    INTEGER NOT NULL DEFAULT (unixepoch())
     );
     ALTER TABLE jobs ADD COLUMN trigger_id INTEGER;
     ALTER TABLE jobs ADD COLUMN event TEXT;
     CREATE INDEX jobs_by_trigger ON jobs (trigger_id);",
    // The message in Telegram that shows how a job is going, and which
    // messages hold the result of which job.
    "ALTER TABLE jobs ADD COLUMN progress_message INTEGER;
     CREATE TABLE results (message_id INTEGER PRIMARY KEY, job INTEGER NOT NULL);",
    // How long a permission lasts: NULL is always, `once` is for the job in
    // `used_by`, and `chat` is for the conversation in `chat`.
    "ALTER TABLE suggestions ADD COLUMN lasts TEXT;
     ALTER TABLE suggestions ADD COLUMN used_by INTEGER;
     ALTER TABLE suggestions ADD COLUMN chat INTEGER;",
    // Jobs that wait for the owner's answer to a suggestion, and since when.
    "ALTER TABLE jobs ADD COLUMN waits_for INTEGER;
     ALTER TABLE jobs ADD COLUMN asked_at INTEGER;",
];

/// How much of a chat the model gets to see again.
const REMEMBERED_JOBS: u32 = 10;
const REMEMBERED_CHARS: u32 = 4_000;
const LISTED_CHATS: u32 = 100;
/// After this long without a word, a Telegram message starts a new
/// conversation: old topics would only cost money and mix in.
const CONVERSATION_SECONDS: i64 = 6 * 60 * 60;

/// Whether a job has waited enough: the owner answered, and the server had a
/// minute to open what they allowed. Without an answer it goes on when a
/// conversation would be over.
const ANSWERED: &str = "(asked_at <= unixepoch() - 21600
    OR NOT EXISTS (SELECT 1 FROM suggestions s
                   WHERE s.id = waits_for
                     AND (s.status = 'waiting'
                          OR (s.status = 'approved' AND s.base IS 'closed'
                              AND s.judged_at > unixepoch() - 60))))";

const REQUEST_PREVIEW_CHARS: usize = 60;

const COLUMNS: &str = "id, request, status, answer, note, turns, cost_usd, attempts, \
    datetime(created_at, 'unixepoch'), datetime(started_at, 'unixepoch'), \
    datetime(finished_at, 'unixepoch'), kind, watch_id, quoted, \
    trigger_id, event, coalesce(finished_at, unixepoch()) - started_at";

/// The text after a command such as `/watch`, when the message is one.
pub fn after_command<'a>(text: &'a str, command: &str) -> Option<&'a str> {
    let rest = text.trim().strip_prefix(command)?;
    (rest.is_empty() || rest.starts_with(char::is_whitespace)).then(|| rest.trim())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A quick question.
    Ask,
    /// A long task that ends in a report.
    Investigate,
    /// One check of a watch.
    Watch,
    /// A look over the server for things to improve.
    Review,
    /// A task that a trigger started.
    Trigger,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Investigate => "investigate",
            Self::Watch => "watch",
            Self::Review => "review",
            Self::Trigger => "trigger",
        }
    }

    /// Long jobs take notes, end in a report and have the larger budget.
    pub fn is_long(self) -> bool {
        matches!(self, Self::Investigate | Self::Review | Self::Trigger)
    }

    /// Reads a chat message: `/investigate <task>` starts an investigation,
    /// `/review` a review, and anything else is a question.
    pub fn of_message(text: &str) -> (Self, &str) {
        let text = text.trim();
        if let Some(task) = after_command(text, "/investigate") {
            return (Self::Investigate, task);
        }
        match after_command(text, "/review") {
            Some("") => (Self::Review, review::REQUEST),
            Some(focus) => (Self::Review, focus),
            None => (Self::Ask, text),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    pub id: i64,
    pub kind: Kind,
    pub request: String,
    pub status: String,
    pub answer: Option<String>,
    /// The error of a failed job, or why a finished one stopped early.
    pub note: Option<String>,
    pub turns: Option<u32>,
    pub cost_usd: Option<f64>,
    pub attempts: u32,
    /// Times are UTC, as `YYYY-MM-DD HH:MM:SS`.
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// The watch this job checks.
    pub watch_id: Option<i64>,
    /// The message this one replies to.
    pub quoted: Option<String>,
    /// The trigger that started this job, and what happened.
    pub trigger_id: Option<i64>,
    event: Option<String>,
    /// How long it has been running, or how long it took.
    pub seconds: Option<i64>,
}

/// A job that the owner watches in Telegram.
#[derive(Debug)]
pub struct Watched {
    pub job: Job,
    /// The owner's message.
    pub asked: i64,
    /// The message that shows how it is going, once there is one.
    pub progress: Option<i64>,
    /// Whether the owner has the result.
    pub delivered: bool,
    /// Seconds since the owner asked.
    pub age: i64,
}

/// The message that the owner replies to in Telegram.
#[derive(Debug, Clone, PartialEq)]
pub struct Replied {
    /// The job it is the result of, when that is known.
    pub job: Option<i64>,
    pub text: String,
}

/// A question with the message it replies to, marked as a quote.
fn with_quote(request: &str, quoted: Option<&str>) -> String {
    match quoted {
        Some(quoted) => format!(
            "I reply to this message:\n> {}\n\n{request}",
            quoted.trim().replace('\n', "\n> ")
        ),
        None => request.to_owned(),
    }
}

impl Job {
    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            request: row.get(1)?,
            status: row.get(2)?,
            answer: row.get(3)?,
            note: row.get(4)?,
            turns: row.get(5)?,
            cost_usd: row.get(6)?,
            attempts: row.get(7)?,
            created_at: row.get(8)?,
            started_at: row.get(9)?,
            finished_at: row.get(10)?,
            kind: match row.get_ref(11)?.as_str()? {
                "investigate" => Kind::Investigate,
                "watch" => Kind::Watch,
                "review" => Kind::Review,
                "trigger" => Kind::Trigger,
                _ => Kind::Ask,
            },
            watch_id: row.get(12)?,
            quoted: row.get(13)?,
            trigger_id: row.get(14)?,
            event: row.get(15)?,
            seconds: row.get(16)?,
        })
    }

    /// What the owner asks, with the message or the event it is about.
    pub fn question(&self) -> String {
        match &self.event {
            Some(event) => format!("{}\n\n{event}", self.request),
            None => with_quote(&self.request, self.quoted.as_deref()),
        }
    }

    /// How long it took and what it cost, such as `18 s · $0.01`.
    pub fn used(&self) -> String {
        let time = duration(self.seconds.unwrap_or(0));
        match self.cost_usd.unwrap_or(0.0) {
            cost if cost <= 0.0 => time,
            cost if cost < 0.01 => format!("{time} · under $0.01"),
            cost => format!("{time} · ${cost:.2}"),
        }
    }

    /// How to go on with a failed long job, which is too much work to
    /// start over.
    pub fn retry_hint(&self) -> Option<String> {
        (self.kind.is_long() && self.status == FAILED).then(|| {
            format!(
                "Her work so far is kept: 'wren job retry {}' goes on from there.",
                self.id
            )
        })
    }

    /// The request on one line, cut short for lists.
    pub fn short_request(&self) -> String {
        let label = match self.kind {
            Kind::Ask => "",
            Kind::Investigate => "[investigate] ",
            Kind::Watch => "[watch] ",
            Kind::Review => "[review] ",
            Kind::Trigger => "[trigger] ",
        };
        let one_line = format!(
            "{label}{}",
            self.request
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        );
        if one_line.chars().count() <= REQUEST_PREVIEW_CHARS {
            return one_line;
        }
        let kept: String = one_line.chars().take(REQUEST_PREVIEW_CHARS).collect();
        format!("{kept}...")
    }
}

/// A time span in one or two units, such as `1 h 5 min`.
pub fn duration(seconds: i64) -> String {
    match (seconds / 3600, seconds / 60 % 60) {
        (0, 0) => format!("{} s", seconds.max(0)),
        (0, minutes) => format!("{minutes} min"),
        (hours, minutes) => format!("{hours} h {minutes} min"),
    }
}

/// Stands in for the answer of a job that is waiting or running.
fn unfinished(id: i64, notes: &str) -> String {
    let notes = notes.trim();
    if notes.is_empty() {
        return format!("[Job {id} is not finished yet.]");
    }
    // The latest notes say most about how it is going.
    let skipped = notes
        .chars()
        .count()
        .saturating_sub(REMEMBERED_CHARS as usize);
    let latest: String = notes.chars().skip(skipped).collect();
    format!("[Job {id} is not finished yet. My notes so far:\n{latest}]")
}

/// A conversation in `wren ui` or Telegram. Its ID is the ID of its first job.
#[derive(Debug, Clone, PartialEq)]
pub struct Chat {
    pub id: i64,
    /// The first question, which serves as the title.
    pub title: String,
    /// Whether a job in it is still waiting or running.
    pub busy: bool,
}

pub struct Queue {
    pub(crate) conn: Connection,
    /// Shows a restore that the database is in use, see `lock_alone`.
    _in_use: Option<File>,
}

fn lock_file(database: &Path) -> Result<(File, PathBuf), String> {
    let path = database.with_extension("lock");
    // Opened for reading first: when root made it, her own user cannot write
    // to it, and does not have to.
    let file = File::open(&path)
        .or_else(|_| File::create(&path))
        .map_err(|error| format!("could not open '{}': {error}", path.display()))?;
    Ok((file, path))
}

/// Makes sure nothing has the database open, and keeps it that way until the
/// lock is dropped. Whoever has it open would go on with the old file after a
/// restore, and what they write would be lost.
pub fn lock_alone(database: &Path) -> Result<File, String> {
    let (file, path) = lock_file(database)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err("something still uses her database, such as `wren ui` or `wren ask`".to_owned())
        }
        Err(TryLockError::Error(error)) => {
            Err(format!("could not lock '{}': {error}", path.display()))
        }
    }
}

/// Creates a folder that only its owner can look into. One that is there
/// keeps its permissions.
fn create_private_folder(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(path)
}

/// Creates an empty file for a database, which only its owner can read, unless
/// there is one. `SQLite` gives the files beside it the same permissions.
pub fn create_private_file(path: &Path) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(path) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

impl Queue {
    /// Opens the database, creating the file, its folder and the table if needed.
    pub fn open(path: &Path) -> Result<Self, String> {
        if let Some(folder) = path.parent() {
            create_private_folder(folder)
                .map_err(|error| format!("could not create '{}': {error}", folder.display()))?;
        }
        let (in_use, lock_path) = lock_file(path)?;
        match in_use.try_lock_shared() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err("a backup is being restored. Try again in a moment".to_owned());
            }
            Err(TryLockError::Error(error)) => {
                return Err(format!("could not lock '{}': {error}", lock_path.display()));
            }
        }
        create_private_file(path)
            .map_err(|error| format!("could not create '{}': {error}", path.display()))?;
        let conn = Connection::open(path)
            .map_err(|error| format!("could not open '{}': {error}", path.display()))?;
        Self::set_up(conn, Some(in_use))
    }

    fn set_up(mut conn: Connection, in_use: Option<File>) -> Result<Self, String> {
        // The CLI and the daemon share the file, so wait for each other
        // instead of failing, and let readers work while the daemon writes.
        conn.busy_timeout(Duration::from_secs(5)).map_err(db)?;
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .map_err(db)?;
        conn.execute_batch(SCHEMA).map_err(db)?;
        if schema_version(&conn)? < UPGRADES.len() {
            // Look again inside the transaction: the CLI and the daemon may
            // both be opening an old database.
            let upgrade = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db)?;
            for sql in UPGRADES.iter().skip(schema_version(&upgrade)?) {
                upgrade.execute_batch(sql).map_err(db)?;
            }
            upgrade
                .execute_batch(&format!("PRAGMA user_version = {}", UPGRADES.len()))
                .map_err(db)?;
            upgrade.commit().map_err(db)?;
        }
        Ok(Self {
            conn,
            _in_use: in_use,
        })
    }

    /// Starts several steps that count as one. It takes the lock for writing
    /// at once: `SQLite` waits for that, but refuses without waiting when a
    /// step that has read wants to write and someone else wrote in between.
    pub fn writing(&self) -> Result<Transaction<'_>, String> {
        Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate).map_err(db)
    }

    pub fn enqueue(&self, request: &str, kind: Kind) -> Result<i64, String> {
        self.conn
            .execute(
                "INSERT INTO jobs (request, kind) VALUES (?1, ?2)",
                params![request, kind.as_str()],
            )
            .map_err(db)?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Queues a question in a chat, or in a new one. Returns the chat's ID.
    pub fn enqueue_in_chat(
        &self,
        request: &str,
        chat: Option<i64>,
        kind: Kind,
    ) -> Result<i64, String> {
        let adding = self.writing()?;
        let id = self.enqueue(request, kind)?;
        let chat = chat.unwrap_or(id);
        adding
            .execute("UPDATE jobs SET chat = ?2 WHERE id = ?1", params![id, chat])
            .map_err(db)?;
        adding.commit().map_err(db)?;
        Ok(chat)
    }

    /// The most recently used chats first.
    pub fn chats(&self) -> Result<Vec<Chat>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT chat, (SELECT request FROM jobs AS first WHERE first.id = jobs.chat),
                        max(status IN ('queued', 'running', 'asking'))
                 FROM jobs WHERE chat IS NOT NULL
                 GROUP BY chat ORDER BY max(id) DESC LIMIT ?1",
            )
            .map_err(db)?;
        let chats = statement
            .query_map(params![LISTED_CHATS], |row| {
                Ok(Chat {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    busy: row.get(2)?,
                })
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        Ok(chats)
    }

    /// Every job of a chat, oldest first.
    pub fn chat_jobs(&self, chat: i64) -> Result<Vec<Job>, String> {
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT {COLUMNS} FROM jobs WHERE chat = ?1 ORDER BY id"
            ))
            .map_err(db)?;
        let jobs = statement
            .query_map(params![chat], Job::from_row)
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        Ok(jobs)
    }

    /// The latest questions before this job in its chat with their answers,
    /// oldest first, with long texts cut. Work that failed or is not finished
    /// says so, with its `notes` so far. Empty for a job outside any chat.
    pub fn earlier_in_chat(
        &self,
        id: i64,
        notes: &dyn Fn(i64) -> String,
    ) -> Result<Vec<(String, String)>, String> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT substr(request, 1, ?3), substr(coalesce(answer, ''), 1, ?3),
                        id, status, coalesce(note, ''), quoted
                 FROM jobs
                 WHERE chat = (SELECT chat FROM jobs WHERE id = ?1) AND id < ?1
                   AND (status <> 'done' OR answer <> '')
                 ORDER BY id DESC LIMIT ?2",
            )
            .map_err(db)?;
        let mut earlier = statement
            .query_map(params![id, REMEMBERED_JOBS, REMEMBERED_CHARS], |row| {
                let request: String = row.get(0)?;
                let id: i64 = row.get(2)?;
                let quoted: Option<String> = row.get(5)?;
                let answer = match row.get_ref(3)?.as_str()? {
                    DONE => row.get(1)?,
                    FAILED => format!("[Job {id} failed: {}]", row.get_ref(4)?.as_str()?),
                    _ => unfinished(id, &notes(id)),
                };
                Ok((with_quote(&request, quoted.as_deref()), answer))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        earlier.reverse();
        Ok(earlier)
    }

    /// Queues a Telegram message whose result has to be sent back. Returns `None`
    /// when that message is already queued: Telegram repeats a message that
    /// was not confirmed before a restart. It keeps them for a day, and a new
    /// bot counts from 1 again, so only recent jobs are compared.
    ///
    /// It joins the conversation of the job it replies to, or else the latest
    /// one, unless that is over.
    pub fn enqueue_message(
        &self,
        request: &str,
        message_id: i64,
        kind: Kind,
        replied: Option<&Replied>,
    ) -> Result<Option<i64>, String> {
        let adding = self.writing()?;
        let chat = match replied.and_then(|replied| replied.job) {
            Some(job) => self.chat_of(job)?,
            None => None,
        };
        let chat = match chat {
            Some(chat) => Some(chat),
            None => self.open_conversation()?,
        };
        let id: Option<i64> = adding
            .query_row(
                "INSERT INTO jobs (request, message_id, kind, quoted)
                 SELECT ?1, ?2, ?3, ?4 WHERE NOT EXISTS (
                     SELECT 1 FROM jobs
                     WHERE message_id = ?2 AND request = ?1
                       AND created_at > unixepoch() - 2 * 86400)
                 RETURNING id",
                params![
                    request,
                    message_id,
                    kind.as_str(),
                    replied.map(|replied| &replied.text)
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(db)?;
        if let Some(id) = id {
            adding
                .execute(
                    "UPDATE jobs SET chat = ?2 WHERE id = ?1",
                    params![id, chat.unwrap_or(id)],
                )
                .map_err(db)?;
        }
        adding.commit().map_err(db)?;
        Ok(id)
    }

    pub fn chat_of(&self, job_id: i64) -> Result<Option<i64>, String> {
        self.conn
            .query_row(
                "SELECT chat FROM jobs WHERE id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
            .map_err(db)
    }

    /// The conversation that a Telegram message goes on with. One with
    /// unfinished work is never over, however long that takes.
    pub fn open_conversation(&self) -> Result<Option<i64>, String> {
        self.conn
            .query_row(
                "SELECT chat FROM (
                     SELECT chat FROM jobs
                     WHERE message_id IS NOT NULL
                       AND id > (SELECT starts_after FROM conversation)
                     ORDER BY id DESC LIMIT 1) AS latest
                 WHERE (SELECT max(coalesce(finished_at, unixepoch())) FROM jobs
                        WHERE jobs.chat = latest.chat) > unixepoch() - ?1",
                params![CONVERSATION_SECONDS],
                |row| row.get(0),
            )
            .optional()
            .map_err(db)
    }

    /// Makes the next Telegram message start a new conversation.
    pub fn end_conversation(&self) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE conversation SET starts_after = (SELECT coalesce(max(id), 0) FROM jobs)",
                [],
            )
            .map_err(db)?;
        Ok(())
    }

    /// Finished jobs whose result was not sent yet, oldest first, each with
    /// the message it answers. News from a watch, a review or a trigger answers none. It is dropped
    /// after two days, so a bot set up later does not send old news.
    pub fn undelivered(&self) -> Result<Vec<(Job, Option<i64>)>, String> {
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT {COLUMNS}, message_id FROM jobs
                 WHERE delivered_at IS NULL
                   AND (message_id IS NOT NULL
                        OR (kind IN ('watch', 'review', 'trigger') AND chat IS NULL AND silent = 0
                            AND finished_at > unixepoch() - 2 * 86400))
                   AND status IN ('done', 'failed')
                 ORDER BY id"
            ))
            .map_err(db)?;
        let jobs = statement
            .query_map([], |row| Ok((Job::from_row(row)?, row.get(17)?)))
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        Ok(jobs)
    }

    /// What the owner asked in Telegram and is not finished, and what is, but
    /// still has a message that shows how it is going.
    pub fn watched(&self) -> Result<Vec<Watched>, String> {
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT {COLUMNS}, message_id, progress_message, delivered_at IS NOT NULL,
                        unixepoch() - created_at
                 FROM jobs
                 WHERE message_id IS NOT NULL
                   AND (status IN ('queued', 'running', 'asking')
                        OR (progress_message IS NOT NULL AND delivered_at IS NOT NULL))
                 ORDER BY id"
            ))
            .map_err(db)?;
        let watched = statement
            .query_map([], |row| {
                Ok(Watched {
                    job: Job::from_row(row)?,
                    asked: row.get(17)?,
                    progress: row.get(18)?,
                    delivered: row.get(19)?,
                    age: row.get(20)?,
                })
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        Ok(watched)
    }

    pub fn set_progress_message(&self, id: i64, message_id: Option<i64>) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE jobs SET progress_message = ?2 WHERE id = ?1",
                params![id, message_id],
            )
            .map_err(db)?;
        Ok(())
    }

    /// Remembers which message holds the result of a job, for replies to it.
    /// A new bot counts from 1 again, so the latest one wins.
    pub fn remember_result(&self, message_id: i64, job_id: i64) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO results (message_id, job) VALUES (?1, ?2)",
                params![message_id, job_id],
            )
            .map_err(db)?;
        Ok(())
    }

    pub fn job_of_result(&self, message_id: i64) -> Result<Option<i64>, String> {
        self.conn
            .query_row(
                "SELECT job FROM results WHERE message_id = ?1",
                params![message_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db)
    }

    /// How many jobs of any kind she is working on now.
    pub fn running(&self) -> Result<u32, String> {
        self.conn
            .query_row(
                "SELECT count(*) FROM jobs WHERE status = 'running'",
                [],
                |row| row.get(0),
            )
            .map_err(db)
    }

    /// The current time in words, for the prompt. `SQLite` knows the server's
    /// time zone, which the standard library does not.
    pub fn now(&self) -> Result<String, String> {
        const DAYS: [&str; 7] = [
            "Sunday",
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
        ];
        self.conn
            .query_row(
                "SELECT CAST(strftime('%w', at, 'unixepoch') AS INTEGER),
                        strftime('%Y-%m-%d %H:%M', at, 'unixepoch'),
                        strftime('%Y-%m-%d %H:%M', at, 'unixepoch', 'localtime')
                 FROM (SELECT unixepoch() AS at)",
                [],
                |row| {
                    let (day, utc, local): (usize, String, String) =
                        (row.get::<_, u8>(0)?.into(), row.get(1)?, row.get(2)?);
                    Ok(format!(
                        "{} {utc} UTC ({local} on the server's own clock)",
                        DAYS[day % 7]
                    ))
                },
            )
            .map_err(db)
    }

    /// The date on the server's own clock.
    pub fn today(&self) -> Result<String, String> {
        self.conn
            .query_row("SELECT date('now', 'localtime')", [], |row| row.get(0))
            .map_err(db)
    }

    pub fn mark_delivered(&self, id: i64) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE jobs SET delivered_at = unixepoch() WHERE id = ?1",
                params![id],
            )
            .map_err(db)?;
        Ok(())
    }

    /// Takes the oldest queued job of this kind and marks it running.
    pub fn claim_next(&self, kind: Kind) -> Result<Option<Job>, String> {
        self.claim(kind, false)
    }

    /// The same, but only a job that the owner waits for: no watch check, no
    /// scheduled review, and none that a trigger started.
    pub fn claim_asked_for(&self, kind: Kind) -> Result<Option<Job>, String> {
        self.claim(kind, true)
    }

    fn claim(&self, kind: Kind, asked_for: bool) -> Result<Option<Job>, String> {
        self.conn
            .query_row(
                &format!(
                    "UPDATE jobs
                     SET status = 'running', started_at = unixepoch(), attempts = attempts + 1
                     WHERE id = (SELECT id FROM jobs
                                 WHERE kind = ?1
                                   AND (status = 'queued'
                                        OR (status = 'asking' AND {ANSWERED}))
                                   AND NOT (?2 AND (watch_id IS NOT NULL OR scheduled))
                                 ORDER BY id LIMIT 1)
                     RETURNING {COLUMNS}"
                ),
                params![kind.as_str(), asked_for],
                Job::from_row,
            )
            .optional()
            .map_err(db)
    }

    /// The oldest finished job nobody looked back on yet. Marks it at once: a
    /// missed suggestion is better than one that crashes her again and again.
    /// Checks and what triggers start teach nothing about the owner.
    pub fn next_to_reflect(&self) -> Result<Option<Job>, String> {
        self.conn
            .query_row(
                &format!(
                    "UPDATE jobs SET reflected = 1
                     WHERE id = (SELECT id FROM jobs
                                 WHERE reflected = 0 AND status = 'done'
                                   AND watch_id IS NULL AND trigger_id IS NULL
                                 ORDER BY id LIMIT 1)
                     RETURNING {COLUMNS}"
                ),
                [],
                Job::from_row,
            )
            .optional()
            .map_err(db)
    }

    /// Records how far a running job is. Getting further than before clears
    /// earlier restarts: only a job that keeps failing at the same step is
    /// given up on.
    pub fn progressed(&self, id: i64, turns: u32, cost_usd: f64) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE jobs SET turns = ?2, cost_usd = ?3, attempts = 1 WHERE id = ?1",
                params![id, turns, cost_usd],
            )
            .map_err(db)?;
        Ok(())
    }

    /// Puts a failed job back in the queue, to go on where it stopped.
    /// The owner asked for it, so it is not a scheduled one any more. Returns
    /// false when there is no such failed job.
    pub fn retry(&self, id: i64) -> Result<bool, String> {
        let changed = self
            .conn
            .execute(
                "UPDATE jobs
                 SET status = 'queued', note = NULL, attempts = 0, finished_at = NULL,
                     delivered_at = NULL, scheduled = 0
                 WHERE id = ?1 AND status = 'failed'",
                params![id],
            )
            .map_err(db)?;
        Ok(changed == 1)
    }

    /// Notes for which suggestion a job waits, or that it has the answer.
    pub fn wait_for(&self, id: i64, suggestion: Option<i64>) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE jobs SET waits_for = ?2, asked_at = unixepoch() WHERE id = ?1",
                params![id, suggestion],
            )
            .map_err(db)?;
        Ok(())
    }

    /// The suggestion that a job waits for, and whether it has waited enough.
    pub fn waits_for(&self, id: i64) -> Result<Option<(i64, bool)>, String> {
        self.conn
            .query_row(
                &format!(
                    "SELECT waits_for, {ANSWERED} FROM jobs
                     WHERE id = ?1 AND waits_for IS NOT NULL"
                ),
                params![id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db)
    }

    /// The job that waits for this suggestion, with its chat.
    pub fn waiting_job(&self, suggestion: i64) -> Result<Option<(i64, Option<i64>)>, String> {
        self.conn
            .query_row(
                "SELECT id, chat FROM jobs
                 WHERE waits_for = ?1 AND status IN ('running', 'asking') ORDER BY id LIMIT 1",
                params![suggestion],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db)
    }

    /// Sets a job aside until the owner has answered, so others can run.
    pub fn set_aside(&self, id: i64) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE jobs SET status = 'asking', attempts = 0 WHERE id = ?1",
                params![id],
            )
            .map_err(db)?;
        Ok(())
    }

    pub fn finish(&self, id: i64, outcome: &Outcome) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE jobs
                 SET status = 'done', answer = ?2, note = ?3, turns = ?4, cost_usd = ?5,
                     finished_at = unixepoch()
                 WHERE id = ?1",
                params![
                    id,
                    outcome.answer,
                    outcome.stopped,
                    outcome.turns,
                    outcome.cost_usd
                ],
            )
            .map_err(db)?;
        Ok(())
    }

    pub fn fail(&self, id: i64, error: &str) -> Result<(), String> {
        self.conn
            .execute(
                "UPDATE jobs SET status = 'failed', note = ?2, finished_at = unixepoch()
                 WHERE id = ?1",
                params![id, error],
            )
            .map_err(db)?;
        Ok(())
    }

    /// Puts jobs a restart cut off back in the queue. Call once at startup,
    /// before the worker claims anything. Returns how many rows it touched.
    pub fn recover_interrupted(&self) -> Result<usize, String> {
        self.conn
            .execute(
                "UPDATE jobs
                 SET status = CASE WHEN attempts >= ?1 THEN 'failed' ELSE 'queued' END,
                     note = CASE WHEN attempts >= ?1
                                 THEN 'gave up: interrupted by a restart ' || attempts || ' times'
                                 ELSE note END,
                     finished_at = CASE WHEN attempts >= ?1 THEN unixepoch() ELSE NULL END
                 WHERE status = 'running'",
                params![MAX_ATTEMPTS],
            )
            .map_err(db)
    }

    pub fn get(&self, id: i64) -> Result<Option<Job>, String> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM jobs WHERE id = ?1"),
                params![id],
                Job::from_row,
            )
            .optional()
            .map_err(db)
    }

    /// The newest jobs first, without the checks that had nothing to say.
    pub fn list(&self, limit: u32) -> Result<Vec<Job>, String> {
        let mut statement = self
            .conn
            .prepare(&format!(
                "SELECT {COLUMNS} FROM jobs WHERE silent = 0 ORDER BY id DESC LIMIT ?1"
            ))
            .map_err(db)?;
        let jobs = statement
            .query_map(params![limit], Job::from_row)
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        Ok(jobs)
    }
}

#[cfg(test)]
impl Queue {
    /// How many checks of a watch are stored.
    pub fn checks(&self, watch_id: i64) -> Result<usize, String> {
        let count: u32 = self
            .conn
            .query_row(
                "SELECT count(*) FROM jobs WHERE watch_id = ?1",
                params![watch_id],
                |row| row.get(0),
            )
            .map_err(db)?;
        Ok(count as usize)
    }
}

fn schema_version(conn: &Connection) -> Result<usize, String> {
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(db)?;
    Ok(version as usize)
}

const BUSY: &str = "the job database is busy";

#[allow(clippy::needless_pass_by_value)]
pub(crate) fn db(error: rusqlite::Error) -> String {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => format!("{BUSY}: {error}"),
        _ => format!("job database error: {error}"),
    }
}

/// Whether someone else was writing for so long that a step gave up. Nothing
/// is broken then, and the step can be tried again.
pub fn is_busy(error: &str) -> bool {
    error.contains(BUSY)
}

#[cfg(test)]
pub mod tests {
    use rusqlite::Connection;

    use super::{DONE, FAILED, Kind, MAX_ATTEMPTS, QUEUED, Queue, RUNNING, Replied, SCHEMA};
    use crate::agent::agent_loop::Outcome;

    pub fn memory_queue() -> Queue {
        let conn = Connection::open_in_memory().expect("in-memory database");
        Queue::set_up(conn, None).expect("schema")
    }

    pub fn outcome(answer: &str) -> Outcome {
        Outcome {
            waits: false,
            answer: answer.to_owned(),
            turns: 2,
            cost_usd: 0.01,
            stopped: None,
            looks: Vec::new(),
        }
    }

    #[test]
    fn jobs_are_claimed_oldest_first_and_only_once() {
        let queue = memory_queue();
        let first = queue.enqueue("first", Kind::Ask).expect("enqueue");
        let second = queue.enqueue("second", Kind::Ask).expect("enqueue");

        let claimed = queue.claim_next(Kind::Ask).expect("claim").expect("a job");
        assert_eq!(claimed.id, first);
        assert_eq!(claimed.status, RUNNING);
        assert_eq!(claimed.attempts, 1);
        assert!(claimed.started_at.is_some());

        assert_eq!(
            queue
                .claim_next(Kind::Ask)
                .expect("claim")
                .expect("a job")
                .id,
            second
        );
        assert!(queue.claim_next(Kind::Ask).expect("claim").is_none());
    }

    #[test]
    fn finish_stores_the_outcome() {
        let queue = memory_queue();
        let id = queue.enqueue("disk?", Kind::Ask).expect("enqueue");
        queue.claim_next(Kind::Ask).expect("claim");
        queue.finish(id, &outcome("40% full")).expect("finish");

        let job = queue.get(id).expect("get").expect("the job");
        assert_eq!(job.status, DONE);
        assert_eq!(job.answer.as_deref(), Some("40% full"));
        assert_eq!(job.turns, Some(2));
        assert_eq!(job.cost_usd, Some(0.01));
        assert!(job.finished_at.is_some());
    }

    #[test]
    fn fail_stores_the_error() {
        let queue = memory_queue();
        let id = queue.enqueue("disk?", Kind::Ask).expect("enqueue");
        queue.claim_next(Kind::Ask).expect("claim");
        queue.fail(id, "model API returned 500").expect("fail");

        let job = queue.get(id).expect("get").expect("the job");
        assert_eq!(job.status, FAILED);
        assert_eq!(job.note.as_deref(), Some("model API returned 500"));
    }

    #[test]
    fn a_job_cut_off_by_a_restart_goes_back_in_the_queue() {
        let queue = memory_queue();
        let id = queue.enqueue("long one", Kind::Ask).expect("enqueue");
        let done = queue.enqueue("already done", Kind::Ask).expect("enqueue");
        queue.claim_next(Kind::Ask).expect("claim");

        // The daemon dies here, then starts again.
        assert_eq!(queue.recover_interrupted().expect("recover"), 1);

        let job = queue.get(id).expect("get").expect("the job");
        assert_eq!(job.status, QUEUED);
        assert_eq!(
            queue
                .claim_next(Kind::Ask)
                .expect("claim")
                .expect("a job")
                .id,
            id
        );
        assert_eq!(
            queue.get(done).expect("get").expect("the job").status,
            QUEUED
        );
    }

    #[test]
    fn a_job_that_keeps_getting_cut_off_is_given_up_on() {
        let queue = memory_queue();
        let id = queue
            .enqueue("crashes the daemon", Kind::Ask)
            .expect("enqueue");
        for _ in 0..MAX_ATTEMPTS {
            assert!(queue.claim_next(Kind::Ask).expect("claim").is_some());
            queue.recover_interrupted().expect("recover");
        }

        let job = queue.get(id).expect("get").expect("the job");
        assert_eq!(job.status, FAILED);
        assert!(
            job.note
                .expect("a note")
                .contains("interrupted by a restart")
        );
        assert!(queue.claim_next(Kind::Ask).expect("claim").is_none());
    }

    #[test]
    fn progress_keeps_a_job_from_being_given_up_on() {
        let queue = memory_queue();
        let id = queue.enqueue("long one", Kind::Ask).expect("enqueue");
        for turns in 1..=MAX_ATTEMPTS * 2 {
            assert!(queue.claim_next(Kind::Ask).expect("claim").is_some());
            queue.progressed(id, turns, 0.0).expect("progress");
            queue.recover_interrupted().expect("recover");
        }
        let job = queue.get(id).expect("get").expect("the job");
        assert_eq!((job.status.as_str(), job.turns), (QUEUED, Some(6)));
    }

    #[test]
    fn a_failed_job_can_be_retried_and_is_delivered_again() {
        let queue = memory_queue();
        let id = queue
            .enqueue_message("a", 5, Kind::Investigate, None)
            .expect("queue")
            .expect("id");
        assert!(!queue.retry(id).expect("retry"));
        queue.claim_next(Kind::Investigate).expect("claim");
        queue.fail(id, "no credit").expect("fail");
        queue.mark_delivered(id).expect("mark");

        assert!(queue.retry(id).expect("retry"));
        let job = queue.claim_next(Kind::Investigate).expect("claim");
        assert_eq!(job.expect("a job").note, None);
        queue.finish(id, &outcome("report")).expect("finish");
        assert_eq!(queue.undelivered().expect("list").len(), 1);
    }

    #[test]
    fn what_a_job_used_is_told_in_short() {
        let queue = memory_queue();
        let id = queue.enqueue("a", Kind::Ask).expect("enqueue");
        let mut job = queue.get(id).expect("get").expect("the job");
        for (seconds, cost, expected) in [
            (None, None, "0 s"),
            (Some(18), Some(0.012), "18 s · $0.01"),
            (Some(59), Some(0.0004), "59 s · under $0.01"),
            (Some(200), Some(1.5), "3 min · $1.50"),
            (Some(3900), None, "1 h 5 min"),
        ] {
            (job.seconds, job.cost_usd) = (seconds, cost);
            assert_eq!(job.used(), expected);
        }
    }

    #[test]
    fn a_job_is_watched_until_its_progress_message_is_gone() {
        let queue = memory_queue();
        queue
            .enqueue("not from Telegram", Kind::Ask)
            .expect("queue");
        let id = queue
            .enqueue_message("a", 5, Kind::Investigate, None)
            .expect("queue")
            .expect("id");
        let watched = || {
            let all = queue.watched().expect("list");
            all.first()
                .map(|w| (w.job.id, w.asked, w.progress, w.delivered))
        };
        assert_eq!(watched(), Some((id, 5, None, false)));
        queue.set_progress_message(id, Some(6)).expect("set");
        queue.finish(id, &outcome("report")).expect("finish");
        assert_eq!(watched(), None, "the result goes first");
        queue.mark_delivered(id).expect("mark");
        assert_eq!(watched(), Some((id, 5, Some(6), true)));
        queue.set_progress_message(id, None).expect("set");
        assert_eq!(watched(), None);
    }

    #[test]
    fn each_kind_has_its_own_line() {
        let queue = memory_queue();
        let long = queue.enqueue("long", Kind::Investigate).expect("enqueue");
        let quick = queue.enqueue("quick", Kind::Ask).expect("enqueue");
        let claimed = |kind| queue.claim_next(kind).expect("claim").map(|job| job.id);
        assert_eq!(claimed(Kind::Ask), Some(quick));
        assert_eq!(claimed(Kind::Ask), None);
        assert_eq!(claimed(Kind::Investigate), Some(long));
    }

    #[test]
    fn only_the_whole_word_investigate_starts_one() {
        for (text, expected) in [
            (
                " /investigate  why slow? ",
                (Kind::Investigate, "why slow?"),
            ),
            ("/investigate", (Kind::Investigate, "")),
            ("/review", (Kind::Review, crate::review::REQUEST)),
            ("/review nginx", (Kind::Review, "nginx")),
            ("/investigated it", (Kind::Ask, "/investigated it")),
            ("investigate this", (Kind::Ask, "investigate this")),
        ] {
            assert_eq!(Kind::of_message(text), expected);
        }
    }

    #[test]
    fn list_shows_newest_first_up_to_the_limit() {
        let queue = memory_queue();
        for request in ["a", "b", "c"] {
            queue.enqueue(request, Kind::Ask).expect("enqueue");
        }
        let requests: Vec<String> = queue
            .list(2)
            .expect("list")
            .into_iter()
            .map(|job| job.request)
            .collect();
        assert_eq!(requests, ["c", "b"]);
    }

    #[test]
    fn a_repeated_chat_message_is_queued_once() {
        let queue = memory_queue();
        assert!(
            queue
                .enqueue_message("disk?", 5, Kind::Ask, None)
                .expect("queue")
                .is_some()
        );
        assert!(
            queue
                .enqueue_message("disk?", 5, Kind::Ask, None)
                .expect("queue")
                .is_none()
        );
        assert!(
            queue
                .enqueue_message("disk?", 6, Kind::Ask, None)
                .expect("queue")
                .is_some()
        );
    }

    #[test]
    fn only_finished_chat_jobs_are_delivered_and_only_once() {
        let queue = memory_queue();
        let from_cli = queue.enqueue("cli", Kind::Ask).expect("enqueue");
        let done = queue
            .enqueue_message("a", 5, Kind::Ask, None)
            .expect("queue")
            .expect("id");
        let failed = queue
            .enqueue_message("b", 6, Kind::Ask, None)
            .expect("queue")
            .expect("id");
        assert!(queue.undelivered().expect("list").is_empty());

        queue.finish(from_cli, &outcome("x")).expect("finish");
        queue.finish(done, &outcome("y")).expect("finish");
        queue.fail(failed, "model is down").expect("fail");
        let waiting: Vec<_> = queue
            .undelivered()
            .expect("list")
            .into_iter()
            .map(|(job, message_id)| (job.id, message_id))
            .collect();
        assert_eq!(waiting, [(done, Some(5)), (failed, Some(6))]);

        queue.mark_delivered(done).expect("mark");
        queue.mark_delivered(failed).expect("mark");
        assert!(queue.undelivered().expect("list").is_empty());
    }

    #[test]
    fn chats_keep_their_own_history() {
        let queue = memory_queue();
        let disk = queue
            .enqueue_in_chat("disk?", None, Kind::Ask)
            .expect("queue");
        let other = queue
            .enqueue_in_chat("uptime?", None, Kind::Ask)
            .expect("queue");
        assert_eq!(
            queue
                .enqueue_in_chat("in GB?", Some(disk), Kind::Ask)
                .expect("queue"),
            disk
        );
        queue.finish(disk, &outcome("40% full")).expect("finish");
        queue.finish(other, &outcome("3 days")).expect("finish");

        let jobs = queue.chat_jobs(disk).expect("jobs");
        let requests: Vec<_> = jobs.iter().map(|job| job.request.as_str()).collect();
        assert_eq!(requests, ["disk?", "in GB?"]);
        assert_eq!(
            queue
                .earlier_in_chat(jobs[1].id, &no_notes)
                .expect("earlier"),
            [("disk?".to_owned(), "40% full".to_owned())]
        );

        let chats: Vec<_> = queue
            .chats()
            .expect("chats")
            .into_iter()
            .map(|chat| (chat.id, chat.title, chat.busy))
            .collect();
        assert_eq!(
            chats,
            [
                (disk, "disk?".to_owned(), true),
                (other, "uptime?".to_owned(), false)
            ]
        );

        let from_cli = queue.enqueue("alone", Kind::Ask).expect("enqueue");
        let earlier = queue.earlier_in_chat(from_cli, &no_notes);
        assert!(earlier.expect("earlier").is_empty());
    }

    fn no_notes(_: i64) -> String {
        String::new()
    }

    /// Queues a Telegram message, and returns its job and conversation.
    fn message(queue: &Queue, number: i64, replied: Option<&Replied>) -> (i64, i64) {
        let id = queue
            .enqueue_message(&format!("question {number}"), number, Kind::Ask, replied)
            .expect("queue")
            .expect("id");
        (id, queue.chat_of(id).expect("chat").expect("a chat"))
    }

    #[test]
    fn telegram_messages_are_one_conversation_until_it_ends() {
        let queue = memory_queue();
        let (first, chat) = message(&queue, 1, None);
        assert_eq!(chat, first);
        // Unfinished work keeps it open, however old it is.
        let age = "UPDATE jobs SET created_at = created_at - 90000,
                                   finished_at = finished_at - 90000";
        queue.conn.execute(age, []).expect("age");
        assert_eq!(message(&queue, 2, None).1, chat);

        for id in [first, first + 1] {
            queue.finish(id, &outcome("answer")).expect("finish");
        }
        assert_eq!(message(&queue, 3, None).1, chat);
        queue.finish(first + 2, &outcome("x")).expect("finish");
        // A question from elsewhere is not part of it.
        queue
            .enqueue_in_chat("in the UI", None, Kind::Ask)
            .expect("queue");
        assert_eq!(message(&queue, 4, None).1, chat);

        queue.end_conversation().expect("end");
        let (_, second) = message(&queue, 5, None);
        assert_ne!(second, chat);
        assert_eq!(message(&queue, 6, None).1, second);

        // A reply goes back to an old conversation, and stays there.
        let replied = Replied {
            job: Some(first),
            text: "answer".to_owned(),
        };
        assert_eq!(message(&queue, 7, Some(&replied)).1, chat);
        assert_eq!(message(&queue, 8, None).1, chat);

        let done = "UPDATE jobs SET status = 'done', finished_at = unixepoch()";
        queue.conn.execute(done, []).expect("finish all");
        queue.conn.execute(age, []).expect("age");
        let (id, third) = message(&queue, 9, None);
        assert_eq!(third, id, "went on after a day of silence");
    }

    #[test]
    fn a_conversation_shows_quotes_and_work_without_an_answer() {
        let queue = memory_queue();
        let alert = Replied {
            job: None,
            text: "The site is down.\nError 502".to_owned(),
        };
        let (why, _) = message(&queue, 1, Some(&alert));
        let (failed, _) = message(&queue, 2, None);
        let (running, _) = message(&queue, 3, None);
        let (waiting, _) = message(&queue, 4, None);
        let (last, _) = message(&queue, 5, None);
        queue.finish(why, &outcome("The disk is full")).expect("ok");
        queue.fail(failed, "model is down").expect("fail");

        let job = queue.get(why).expect("get").expect("the job");
        let asked = "I reply to this message:\n> The site is down.\n> Error 502\n\nquestion 1";
        assert_eq!(job.question(), asked);

        let notes = |id| {
            if id == running {
                format!("{}- the latest", "x".repeat(5000))
            } else {
                String::new()
            }
        };
        let earlier = queue.earlier_in_chat(last, &notes).expect("earlier");
        assert_eq!(
            earlier[0],
            (asked.to_owned(), "The disk is full".to_owned())
        );
        assert_eq!(
            earlier[1].1,
            format!("[Job {failed} failed: model is down]")
        );
        assert!(earlier[2].1.ends_with("- the latest]"), "{}", earlier[2].1);
        assert!(earlier[2].1.len() < 4100);
        assert_eq!(
            earlier[3].1,
            format!("[Job {waiting} is not finished yet.]")
        );
        assert_eq!(earlier.len(), 4);
    }

    #[test]
    fn a_phase_2_database_is_upgraded_and_keeps_its_jobs() {
        let conn = Connection::open_in_memory().expect("in-memory database");
        conn.execute_batch(SCHEMA).expect("old schema");
        conn.execute("INSERT INTO jobs (request) VALUES ('old')", [])
            .expect("old job");
        conn.execute(
            "INSERT INTO jobs (request, turns, cost_usd, finished_at)
             VALUES ('paid', 3, 0.25, unixepoch())",
            [],
        )
        .expect("paid job");

        let queue = Queue::set_up(conn, None).expect("upgrade");
        assert_eq!(queue.get(1).expect("get").expect("job").request, "old");
        let spent: (String, i64, f64) = queue
            .conn
            .query_row("SELECT kind, source, cost_usd FROM spending", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .expect("one row");
        assert_eq!(spent, ("ask".to_owned(), 2, 0.25));
        assert!(
            queue
                .enqueue_message("new", 5, Kind::Ask, None)
                .expect("queue")
                .is_some()
        );

        Queue::set_up(queue.conn, None).expect("a second upgrade does nothing");
    }

    #[cfg(unix)]
    #[test]
    fn what_she_creates_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("wren-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let path = crate::database_path(&root);
        let queue = Queue::open(&path).expect("open");
        queue.enqueue("private", Kind::Ask).expect("enqueue");
        let mode = |path: &std::path::Path| {
            let metadata = std::fs::metadata(path).expect("metadata");
            metadata.permissions().mode() & 0o777
        };
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&root.join("wren.db-wal")), 0o600);
        drop(queue);
        std::fs::remove_dir_all(&root).expect("clean up");
    }

    #[test]
    fn a_missing_job_is_none() {
        assert!(memory_queue().get(99).expect("get").is_none());
    }
}
