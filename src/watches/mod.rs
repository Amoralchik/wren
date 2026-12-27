//! Watches: checks on a schedule that stay silent until something changes.
//!
//! A watch keeps what the owner was last told. Every check is a job that
//! compares the present with that, not with the check before it, so a slow
//! drift is noticed too.
//!
//! When the tool calls of the last check all return the same again, nothing
//! has changed and the model is not asked. The first check of each day always
//! asks it: a backup that stopped looks the same day after day.

pub mod schedule;

use std::convert::Infallible;
use std::path::Path;
use std::thread;
use std::time::Duration;

use rusqlite::{OptionalExtension, Row, params};

use crate::agent::agent_loop::{Look, Outcome};
use crate::jobs::queue::{Job, Queue, db};
use crate::jobs::worker;
use crate::review;
use crate::spending;
use schedule::{EXAMPLES, Schedule};

const TICK: Duration = Duration::from_secs(1);
/// Failures in a row before the owner hears about it. One can be a hiccup.
const FAILURES_TO_TELL: u32 = 3;
/// Silent checks kept per watch, to look into when something seems off.
const KEPT_CHECKS: u32 = 10;
const DAY: i64 = 24 * 60 * 60;
/// Checks do not start on the second, and a day in spring has 23 hours. A
/// reminder may come this much early, so it is not a whole check late.
const EARLY: i64 = 2 * 60 * 60;

const COLUMNS: &str = "id, request, schedule, state, failures, checked_minute, problem_since, \
    reminded_at, unixepoch(), \
    (SELECT datetime(max(finished_at), 'unixepoch', 'localtime') FROM jobs
     WHERE watch_id = watches.id)";

#[derive(Debug, Clone, PartialEq)]
pub struct Watch {
    pub id: i64,
    pub request: String,
    /// In the owner's words, such as `every 30m`.
    pub schedule: String,
    /// What the owner was last told. `None` until the first check worked.
    pub state: Option<String>,
    /// Failed checks in a row.
    pub failures: u32,
    /// Runs up to this minute, in local time, are dealt with.
    checked_minute: i64,
    pub problem: Option<Problem>,
    /// Local time, as `YYYY-MM-DD HH:MM:SS`.
    pub last_check: Option<String>,
}

/// A state the owner should do something about.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Problem {
    /// How long it has been there.
    seconds: i64,
    /// Since the owner was told, or last reminded.
    since_reminder: i64,
}

impl Problem {
    /// Whole days to move the last reminder by, when it is time for one.
    /// Whole days keep it at the time of day the owner first heard of it.
    fn days_to_remind(self) -> Option<i64> {
        let days = (self.since_reminder + EARLY) / DAY;
        (days > 0).then_some(days)
    }
}

/// Such as `3 hours`, rounded down.
pub fn duration(seconds: i64) -> String {
    let minutes = seconds / 60;
    let (count, unit) = match minutes {
        ..1 => return "less than a minute".to_owned(),
        1..60 => (minutes, "minute"),
        60..1440 => (minutes / 60, "hour"),
        _ => (minutes / 1440, "day"),
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

impl Watch {
    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            request: row.get(1)?,
            schedule: row.get(2)?,
            state: row.get(3)?,
            failures: row.get(4)?,
            checked_minute: row.get(5)?,
            problem: match (row.get::<_, Option<i64>>(6)?, row.get::<_, Option<i64>>(7)?) {
                (Some(since), Some(reminded_at)) => {
                    let now: i64 = row.get(8)?;
                    Some(Problem {
                        seconds: now - since,
                        since_reminder: now - reminded_at,
                    })
                }
                _ => None,
            },
            last_check: row.get(9)?,
        })
    }

    /// The task for the model: what to check, and what to compare it with.
    pub fn question(&self) -> String {
        match &self.state {
            Some(state) => format!(
                "Check this: {}\n\nWhat the owner was last told:\n{state}",
                self.request
            ),
            None => format!(
                "Check this: {}\n\nThis is the first check, so there is nothing to compare with.",
                self.request
            ),
        }
    }

    /// Several lines for a list.
    pub fn describe(&self) -> String {
        let state = self.state.as_deref().unwrap_or("not checked yet");
        let mut lines = vec![
            format!("{}. {} ({})", self.id, self.request, self.schedule),
            format!("   {}", state.trim().replace('\n', "\n   ")),
        ];
        if let Some(problem) = self.problem {
            lines.push(format!("   a problem for {}", duration(problem.seconds)));
        }
        if let Some(last_check) = &self.last_check {
            lines.push(format!("   last check: {last_check}"));
        }
        if self.failures > 0 {
            lines.push(format!("   failed checks in a row: {}", self.failures));
        }
        lines.join("\n")
    }
}

/// Adds a watch from text such as `every 30m is the site up?`, and queues its
/// first check at once. Returns a confirmation for the owner.
pub fn add(queue: &Queue, text: &str) -> Result<String, String> {
    let (schedule, when, request) = Schedule::split(text)?;
    if request.is_empty() {
        return Err(format!(
            "Say what to watch after '{when}', such as '{when} is the disk over 80% full?'"
        ));
    }
    let adding = queue.writing()?;
    adding
        .execute(
            "INSERT INTO watches (request, schedule, checked_minute) VALUES (?1, ?2, ?3)",
            params![request, when, local_minute(queue)?],
        )
        .map_err(db)?;
    let id = adding.last_insert_rowid();
    enqueue_check(queue, id, &request)?;
    adding.commit().map_err(db)?;

    Ok(format!(
        "Watch {id} added: {when}, up to {} a day. I look now, then only report changes.",
        schedule.runs_per_day()
    ))
}

/// Removes a watch and its waiting checks. Returns whether there was one.
pub fn remove(queue: &Queue, id: i64) -> Result<bool, String> {
    let removing = queue.writing()?;
    removing
        .execute(
            "DELETE FROM jobs WHERE watch_id = ?1 AND status = 'queued'",
            params![id],
        )
        .map_err(db)?;
    let removed = removing
        .execute("DELETE FROM watches WHERE id = ?1", params![id])
        .map_err(db)?;
    removing.commit().map_err(db)?;
    Ok(removed == 1)
}

pub fn list(queue: &Queue) -> Result<Vec<Watch>, String> {
    let mut statement = queue
        .conn
        .prepare(&format!("SELECT {COLUMNS} FROM watches ORDER BY id"))
        .map_err(db)?;
    let watches = statement
        .query_map([], Watch::from_row)
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    Ok(watches)
}

/// The list as text, for the chat and the command line.
pub fn overview(queue: &Queue) -> Result<String, String> {
    let watches = list(queue)?;
    if watches.is_empty() {
        return Ok(format!("No watches yet. {EXAMPLES}."));
    }
    let lines: Vec<String> = watches.iter().map(Watch::describe).collect();
    Ok(lines.join("\n\n"))
}

pub fn get(queue: &Queue, id: i64) -> Result<Option<Watch>, String> {
    queue
        .conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM watches WHERE id = ?1"),
            params![id],
            Watch::from_row,
        )
        .optional()
        .map_err(db)
}

/// Queues checks, and reviews, as they fall due. Returns only on an error.
pub fn run(
    queue: &Queue,
    data_dir: &Path,
    reviews: Option<&Schedule>,
) -> Result<Infallible, String> {
    loop {
        // What falls due while the money is used up runs once afterwards, as
        // after any other pause.
        if !spending::paused(queue)? {
            let now = local_minute(queue)?;
            tick(queue, now)?;
            if let Some(reviews) = reviews {
                review::tick(queue, data_dir, reviews, now)?;
            }
        }
        for job_id in forget_old_checks(queue)? {
            worker::remove_files(data_dir, job_id);
        }
        thread::sleep(TICK);
    }
}

fn tick(queue: &Queue, now: i64) -> Result<(), String> {
    for watch in list(queue)? {
        if !Schedule::parse(&watch.schedule)?.due(watch.checked_minute, now) {
            continue;
        }
        // One step, so a crash can neither skip this check nor repeat it.
        let checking = queue.writing()?;
        checking
            .execute(
                "UPDATE watches SET checked_minute = ?2 WHERE id = ?1",
                params![watch.id, now],
            )
            .map_err(db)?;
        // A check that is still waiting or running is as good as a new one.
        let busy: bool = checking
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM jobs
                 WHERE watch_id = ?1 AND status IN ('queued', 'running'))",
                params![watch.id],
                |row| row.get(0),
            )
            .map_err(db)?;
        if !busy {
            enqueue_check(queue, watch.id, &watch.request)?;
        }
        checking.commit().map_err(db)?;
    }
    Ok(())
}

/// Checks start out silent. `settle` lifts that when there is news.
fn enqueue_check(queue: &Queue, watch_id: i64, request: &str) -> Result<(), String> {
    queue
        .conn
        .execute(
            "INSERT INTO jobs (request, kind, watch_id, silent) VALUES (?1, 'watch', ?2, 1)",
            params![request, watch_id],
        )
        .map_err(db)?;
    Ok(())
}

/// Minutes since 1970 on the server's own clock, which is what schedules mean.
fn local_minute(queue: &Queue) -> Result<i64, String> {
    queue
        .conn
        .query_row(
            "SELECT CAST(strftime('%s', 'now', 'localtime') AS INTEGER) / 60",
            [],
            |row| row.get(0),
        )
        .map_err(db)
}

/// What the last check of a watch looked at, if the model judged it today.
pub fn looks_of_today(queue: &Queue, watch_id: i64) -> Result<Vec<Look>, String> {
    let looks: Option<String> = queue
        .conn
        .query_row(
            "SELECT looks FROM watches
             WHERE id = ?1 AND looks IS NOT NULL AND looked_day = date('now', 'localtime')",
            params![watch_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(db)?;
    // Looks that cannot be read only cost a model call.
    Ok(looks
        .and_then(|looks| serde_json::from_str(&looks).ok())
        .unwrap_or_default())
}

/// The result of a check that found everything as it was.
pub fn unchanged() -> Outcome {
    Outcome {
        waits: false,
        answer: "SAME".to_owned(),
        turns: 0,
        cost_usd: 0.0,
        stopped: None,
        looks: Vec::new(),
    }
}

/// Remembers what the model judged. A check that ran out of its budget may
/// not have seen everything, so the next one asks the model again.
fn remember_looks(queue: &Queue, watch_id: i64, outcome: &Outcome) -> Result<(), String> {
    // From `unchanged`: what is stored still holds.
    if outcome.turns == 0 {
        return Ok(());
    }
    let looks = (outcome.stopped.is_none() && !outcome.looks.is_empty())
        .then(|| serde_json::to_string(&outcome.looks).map_err(|error| error.to_string()))
        .transpose()?;
    queue
        .conn
        .execute(
            "UPDATE watches SET looks = ?2, looked_day = date('now', 'localtime') WHERE id = ?1",
            params![watch_id, looks],
        )
        .map_err(db)?;
    Ok(())
}

/// Stores a new state. A problem that only changes keeps its beginning, and
/// so does one the model said nothing about: only `OK` ends it. Either way the
/// owner hears of it now, so the next reminder is a day away.
fn set_state(
    queue: &Queue,
    watch_id: i64,
    state: &str,
    health: Option<Health>,
) -> Result<(), String> {
    queue
        .conn
        .execute(
            "UPDATE watches SET state = ?2,
                 problem_since = CASE WHEN ?3 THEN coalesce(problem_since, unixepoch())
                                      WHEN ?4 THEN NULL
                                      ELSE problem_since END,
                 reminded_at = CASE WHEN ?3 OR (problem_since IS NOT NULL AND NOT ?4)
                                    THEN unixepoch() END
             WHERE id = ?1",
            params![
                watch_id,
                state,
                health == Some(Health::Problem),
                health == Some(Health::Ok)
            ],
        )
        .map_err(db)?;
    Ok(())
}

/// Stores the result of a check, and decides whether the owner hears of it.
pub fn settle(
    queue: &Queue,
    job: &Job,
    watch_id: i64,
    result: &Result<Outcome, String>,
) -> Result<(), String> {
    let settling = queue.writing()?;
    // Removed while the check was running: finish without a word.
    let watch = get(queue, watch_id)?;
    let first = watch.as_ref().is_some_and(|watch| watch.state.is_none());
    let failures = watch.as_ref().map_or(0, |watch| watch.failures);
    let problem = watch.as_ref().and_then(|watch| watch.problem);
    let told = watch.as_ref().and_then(|watch| watch.state.as_deref());

    let checked = result
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|outcome| Ok((outcome, read_verdict(&outcome.answer, first)?)));
    let mut speak = false;
    match checked {
        Ok((outcome, verdict)) => {
            let mut answer = outcome.answer.clone();
            if let Verdict::Changed { text, health } = verdict {
                speak = true;
                answer = match problem {
                    _ if first => format!("Watching from now on. This is how it is:\n{text}"),
                    Some(problem) if health == Some(Health::Ok) => {
                        format!("Recovered after {}.\n{text}", duration(problem.seconds))
                    }
                    _ => text.clone(),
                };
                set_state(queue, watch_id, &text, health)?;
            } else if let Some(problem) = problem
                && let Some(days) = problem.days_to_remind()
            {
                speak = true;
                answer = format!(
                    "Still a problem after {}:\n{}",
                    duration(problem.seconds),
                    told.unwrap_or_default()
                );
                settling
                    .execute(
                        "UPDATE watches SET reminded_at = reminded_at + ?2 WHERE id = ?1",
                        params![watch_id, days * DAY],
                    )
                    .map_err(db)?;
            } else if failures >= FAILURES_TO_TELL {
                speak = true;
                "The checks work again, and nothing has changed.".clone_into(&mut answer);
            }
            remember_looks(queue, watch_id, outcome)?;
            set_failures(queue, watch_id, 0)?;
            queue.finish(
                job.id,
                &Outcome {
                    waits: false,
                    answer,
                    turns: outcome.turns,
                    cost_usd: outcome.cost_usd,
                    stopped: outcome.stopped.clone(),
                    looks: Vec::new(),
                },
            )?;
        }
        Err(error) => {
            // A watch that never worked is worth knowing about at once.
            let tell_at = if first { 1 } else { FAILURES_TO_TELL };
            speak = failures + 1 == tell_at;
            set_failures(queue, watch_id, failures + 1)?;
            queue.fail(job.id, &error)?;
        }
    }
    if speak && watch.is_some() {
        settling
            .execute("UPDATE jobs SET silent = 0 WHERE id = ?1", params![job.id])
            .map_err(db)?;
    }
    settling.commit().map_err(db)
}

fn set_failures(queue: &Queue, watch_id: i64, failures: u32) -> Result<(), String> {
    queue
        .conn
        .execute(
            "UPDATE watches SET failures = ?2 WHERE id = ?1",
            params![watch_id, failures],
        )
        .map_err(db)?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Health {
    Ok,
    Problem,
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Same,
    Changed {
        text: String,
        /// `None` when the model did not say. Then nothing is claimed: an
        /// open problem stays open, and no new one starts.
        health: Option<Health>,
    },
}

/// Splits off the first word. Models like to dress it up, as in
/// "**CHANGED**:".
pub fn first_word(text: &str) -> (&str, &str) {
    let start = text.trim_start_matches(|c: char| !c.is_alphanumeric());
    let length = start
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(start.len());
    start.split_at(length)
}

/// Splits off `OK` or `PROBLEM`, if the text starts with it.
fn read_health(text: &str) -> (Option<Health>, &str) {
    match first_word(text) {
        ("OK", rest) => (Some(Health::Ok), rest),
        ("PROBLEM", rest) => (Some(Health::Problem), rest),
        _ => (None, text),
    }
}

/// Reads `SAME`, `CHANGED OK`, `CHANGED PROBLEM` or `FAILED` from the first
/// line, and the text after it. `FAILED` is an error, like a check that did
/// not run at all. The first check has nothing to compare, so its state is
/// always news.
fn read_verdict(answer: &str, first: bool) -> Result<Verdict, String> {
    let answer = answer.trim();
    let (word, rest) = first_word(answer);
    let (health, text) = match word {
        "FAILED" => {
            let reason = rest.trim_start_matches(|c: char| !c.is_alphanumeric());
            return Err(format!("the check was not possible: {reason}"));
        }
        "SAME" | "UNCHANGED" if !first => return Ok(Verdict::Same),
        "SAME" | "UNCHANGED" | "CHANGED" => read_health(rest),
        _ if first => read_health(answer),
        _ => {
            return Err(format!(
                "the check did not say SAME or CHANGED: {}",
                crate::agent::truncate(answer, 200)
            ));
        }
    };
    // What is left of the first line. An untouched answer stays as it is.
    let text = if text.len() == answer.len() {
        text
    } else {
        text.trim_start_matches(|c: char| c.is_whitespace() || "*:.`_#-".contains(c))
    };
    if text.is_empty() {
        return Err("the check gave no result".to_owned());
    }
    Ok(Verdict::Changed {
        text: text.to_owned(),
        health,
    })
}

/// Deletes all but the latest silent checks, so a watch that runs for years
/// does not fill the disk. Returns the IDs of the deleted jobs.
fn forget_old_checks(queue: &Queue) -> Result<Vec<i64>, String> {
    let mut statement = queue
        .conn
        .prepare_cached(
            "DELETE FROM jobs WHERE id IN (
                 SELECT id FROM (
                     SELECT id, row_number() OVER (PARTITION BY watch_id, trigger_id ORDER BY id DESC) AS place
                     FROM jobs WHERE silent = 1 AND status IN ('done', 'failed'))
                 WHERE place > ?1)
             RETURNING id",
        )
        .map_err(db)?;
    let ids = statement
        .query_map(params![KEPT_CHECKS], |row| row.get(0))
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::{
        Health, KEPT_CHECKS, Verdict, add, duration, enqueue_check, forget_old_checks, list,
        local_minute, looks_of_today, read_verdict, remove, tick, unchanged,
    };
    use crate::agent::agent_loop::{Look, Outcome};
    use crate::jobs::queue::tests::{memory_queue, outcome};
    use crate::jobs::queue::{Kind, Queue};
    use crate::jobs::worker::run_one;

    /// Runs the waiting check, if there is one, with this answer from the
    /// model. Returns what the owner is sent.
    fn check(queue: &Queue, answer: Result<&str, &str>) -> Option<String> {
        run_one(queue, Kind::Watch, &|_| {
            answer.map(outcome).map_err(str::to_owned)
        })
        .expect("runs")
        .expect("a check was waiting");
        let news = queue.undelivered().expect("list");
        assert!(news.len() <= 1);
        news.into_iter().next().map(|(job, _)| {
            queue.mark_delivered(job.id).expect("mark");
            job.answer.or(job.note).expect("something to say")
        })
    }

    fn state(queue: &Queue) -> Option<String> {
        list(queue).expect("list")[0].state.clone()
    }

    #[test]
    fn five_runs_with_one_change_send_one_message() {
        let queue = memory_queue();
        add(&queue, "every 30m is the site up?").expect("adds");
        let first = check(&queue, Ok("The site is up.")).expect("how it is now");
        assert!(first.ends_with("The site is up."));

        let mut now = local_minute(&queue).expect("now");
        let mut told = Vec::new();
        for answer in [
            "SAME",
            "SAME\nStill up.",
            "**CHANGED**\nThe site is down: error 502.",
            "SAME",
            "SAME",
        ] {
            now += 30;
            tick(&queue, now).expect("tick");
            tick(&queue, now).expect("a second tick in the same minute does nothing");
            told.extend(check(&queue, Ok(answer)));
            assert!(queue.claim_next(Kind::Watch).expect("claim").is_none());
        }
        assert_eq!(told, ["The site is down: error 502."]);
        // The next check compares with what the owner was told.
        assert_eq!(
            state(&queue).as_deref(),
            Some("The site is down: error 502.")
        );
        let question = list(&queue).expect("list")[0].question();
        assert!(question.contains("is the site up?") && question.contains("error 502"));
    }

    #[test]
    fn a_failing_watch_is_reported_once_and_so_is_its_recovery() {
        let queue = memory_queue();
        add(&queue, "every 1h disk?").expect("adds");
        assert!(
            check(&queue, Err("bad key"))
                .expect("told")
                .contains("bad key")
        );

        let mut now = local_minute(&queue).expect("now");
        let mut run = |answer| {
            now += 60;
            tick(&queue, now).expect("tick");
            check(&queue, answer)
        };
        assert!(run(Ok("40% full")).is_some());
        assert_eq!(run(Err("busy")), None);
        assert_eq!(run(Ok("SAME")), None);
        assert_eq!(run(Err("busy")), None);
        assert_eq!(run(Ok("I think it is fine")), None);
        assert_eq!(run(Err("busy")).as_deref(), Some("busy"));
        assert_eq!(run(Err("busy")), None);
        assert!(run(Ok("SAME")).expect("told").contains("work again"));
        assert_eq!(run(Ok("SAME")), None);
        assert_eq!(state(&queue).as_deref(), Some("40% full"));
    }

    #[test]
    fn checks_do_not_pile_up() {
        let queue = memory_queue();
        add(&queue, "every 1m disk?").expect("adds");
        let now = local_minute(&queue).expect("now");
        for minute in 1..=5 {
            tick(&queue, now + minute).expect("tick");
        }
        assert!(check(&queue, Ok("40%")).is_some());
        assert!(queue.claim_next(Kind::Watch).expect("claim").is_none());

        for minute in 6..30 {
            tick(&queue, now + minute).expect("tick");
            assert_eq!(check(&queue, Ok("SAME")), None);
            forget_old_checks(&queue).expect("forget");
        }
        let kept = usize::try_from(KEPT_CHECKS).expect("small");
        assert_eq!(queue.checks(1).expect("checks"), kept + 1);
        // Only the one that said something shows up among the jobs.
        assert_eq!(queue.list(100).expect("list").len(), 1);
    }

    /// Every thread of hers has its own connection, and they write all the time.
    #[test]
    fn results_are_stored_while_others_write() {
        let dir = std::env::temp_dir().join(format!("wren-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let open = || Queue::open(&crate::database_path(&dir)).expect("open");
        let queue = open();
        add(&queue, "every 30m is it up?").expect("adds");
        let watch = list(&queue).expect("list").remove(0);
        let stop = std::sync::atomic::AtomicBool::new(false);
        let order = std::sync::atomic::Ordering::Relaxed;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let other = open();
                while !stop.load(order) {
                    crate::notices::mark_sent(&other, "none").expect("writes");
                    crate::notices::tell_once(&other, "none", "x").expect("writes");
                    other.mark_delivered(1).expect("writes");
                }
            });
            let results: Vec<_> = (0..300)
                .map(|_| {
                    enqueue_check(&queue, watch.id, "is it up?")?;
                    run_one(&queue, Kind::Watch, &|_| Ok(outcome("SAME")))
                })
                .collect();
            stop.store(true, order);
            let failed: Vec<_> = results.iter().filter_map(|r| r.as_ref().err()).collect();
            assert!(
                failed.is_empty(),
                "{} failed: {:?}",
                failed.len(),
                failed[0]
            );
        });
        drop(queue);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn a_removed_watch_says_nothing_more() {
        let queue = memory_queue();
        add(&queue, "every 1m disk?").expect("adds");
        let running = run_one(&queue, Kind::Watch, &|_| {
            assert!(remove(&queue, 1).expect("removes"));
            Ok(outcome("40%"))
        });
        assert!(running.expect("runs").is_some());
        assert!(queue.undelivered().expect("list").is_empty());
        assert!(!remove(&queue, 1).expect("already gone"));

        add(&queue, "every 1m disk?").expect("adds");
        remove(&queue, 2).expect("removes");
        assert!(queue.claim_next(Kind::Watch).expect("claim").is_none());
    }

    #[test]
    fn a_watch_needs_a_schedule_and_a_task() {
        let queue = memory_queue();
        assert!(add(&queue, "is the site up?").is_err());
        assert!(add(&queue, "every 30m").is_err());
        assert!(list(&queue).expect("list").is_empty());
    }

    /// Makes the open problem this much older.
    fn wait(queue: &Queue, hours: i64) {
        queue
            .conn
            .execute(
                "UPDATE watches SET problem_since = problem_since - ?1 * 3600,
                                    reminded_at = reminded_at - ?1 * 3600",
                [hours],
            )
            .expect("update");
    }

    #[test]
    fn an_open_problem_is_reminded_of_once_a_day_until_it_recovers() {
        let queue = memory_queue();
        add(&queue, "every 1h is the site up?").expect("adds");
        assert!(check(&queue, Ok("CHANGED OK\nThe site is up.")).is_some());
        let mut now = local_minute(&queue).expect("now");
        let mut after = |hours, answer| {
            wait(&queue, hours);
            now += 60;
            tick(&queue, now).expect("tick");
            check(&queue, answer)
        };
        assert_eq!(after(48, Ok("SAME")), None, "fine is no problem");
        assert_eq!(
            after(1, Ok("CHANGED PROBLEM\nError 502.")).as_deref(),
            Some("Error 502.")
        );
        assert_eq!(after(20, Ok("SAME")), None);
        // A check that failed knows nothing about the problem.
        assert_eq!(after(4, Err("busy")), None);
        assert_eq!(
            after(1, Ok("SAME")).as_deref(),
            Some("Still a problem after 1 day:\nError 502.")
        );
        // The next one is due a day after the first, not after the reminder.
        assert_eq!(after(20, Ok("SAME")), None);
        assert!(after(2, Ok("SAME")).expect("due").contains("Still"));
        assert_eq!(after(1, Ok("SAME")), None);
        // Three silent days, such as a used-up budget, are one reminder.
        assert!(after(72, Ok("SAME")).expect("due").contains("5 days"));
        assert_eq!(after(1, Ok("SAME")), None);

        // Another problem is still the same trouble.
        assert_eq!(
            after(1, Ok("CHANGED PROBLEM\nError 500.")).as_deref(),
            Some("Error 500.")
        );
        assert_eq!(after(20, Ok("SAME")), None);
        // Without a word on whether it is fine now, the trouble goes on.
        assert_eq!(
            after(1, Ok("CHANGED\nError 503.")).as_deref(),
            Some("Error 503.")
        );
        assert_eq!(after(21, Ok("SAME")), None);
        assert_eq!(
            after(1, Ok("SAME")).as_deref(),
            Some("Still a problem after 6 days:\nError 503.")
        );
        assert!(
            list(&queue).expect("list")[0]
                .describe()
                .contains("a problem for 6 days")
        );
        assert_eq!(
            after(4, Ok("CHANGED OK\nThe site is up.")).as_deref(),
            Some("Recovered after 7 days.\nThe site is up.")
        );
        assert_eq!(state(&queue).as_deref(), Some("The site is up."));
        assert_eq!(after(48, Ok("SAME")), None);
        assert!(after(1, Ok("CHANGED\nIt is slow.")).is_some());
        assert_eq!(after(48, Ok("SAME")), None, "nobody called it a problem");
    }

    #[test]
    fn what_a_check_looked_at_counts_for_its_day_only() {
        let queue = memory_queue();
        add(&queue, "every 1h disk?").expect("adds");
        let looks: Vec<Look> = serde_json::from_str(
            r#"[{"tool":"shell","arguments":"{\"command\":\"df\"}","result":7}]"#,
        )
        .expect("looks");
        let now = local_minute(&queue).expect("now");
        let run = |hour: i64, answer: &str, stopped: Option<&str>| {
            tick(&queue, now + hour * 60).expect("tick");
            run_one(&queue, Kind::Watch, &|_| {
                Ok(Outcome {
                    waits: false,
                    looks: looks.clone(),
                    stopped: stopped.map(str::to_owned),
                    ..outcome(answer)
                })
            })
            .expect("runs");
            looks_of_today(&queue, 1).expect("reads")
        };
        assert_eq!(run(0, "CHANGED OK\n40%", None), looks);
        run_one(&queue, Kind::Watch, &|_| Ok(unchanged())).expect("runs");
        assert_eq!(looks_of_today(&queue, 1), Ok(looks.clone()));

        // Cut short, so it may have missed something.
        assert_eq!(run(1, "SAME", Some("turn budget used up")), []);
        assert_eq!(run(2, "SAME", None), looks);

        queue
            .conn
            .execute(
                "UPDATE watches SET looked_day = date(looked_day, '-1 day')",
                [],
            )
            .expect("update");
        assert_eq!(looks_of_today(&queue, 1), Ok(Vec::new()));
        // A check that was not possible proves nothing about today.
        assert_eq!(run(3, "FAILED\nno curl", None), []);
    }

    #[test]
    fn durations() {
        for (seconds, words) in [
            (59, "less than a minute"),
            (60, "1 minute"),
            (3 * 3600 + 1800, "3 hours"),
            (47 * 3600, "1 day"),
            (48 * 3600, "2 days"),
        ] {
            assert_eq!(duration(seconds), words);
        }
    }

    #[test]
    fn verdicts() {
        let changed = |text: &str, health| {
            Ok(Verdict::Changed {
                text: text.to_owned(),
                health,
            })
        };
        for same in ["SAME", "`UNCHANGED`", "SAME\nStill 40%"] {
            assert_eq!(read_verdict(same, false), Ok(Verdict::Same));
        }
        for (answer, text, health) in [
            ("CHANGED: now 91%", "now 91%", None),
            ("**CHANGED PROBLEM**\n91%", "91%", Some(Health::Problem)),
            ("CHANGED\nPROBLEM\n91%", "91%", Some(Health::Problem)),
            ("CHANGED: OK\n40%", "40%", Some(Health::Ok)),
            ("CHANGED\nOkay again", "Okay again", None),
        ] {
            assert_eq!(read_verdict(answer, false), changed(text, health));
        }
        assert!(read_verdict("CHANGED", false).is_err());
        assert!(read_verdict("CHANGED OK", false).is_err());
        assert!(read_verdict("Changed files are fine", false).is_err());
        assert!(read_verdict("OK\nall fine", false).is_err());
        assert!(read_verdict("", true).is_err());
        for first in [true, false] {
            assert_eq!(
                read_verdict("FAILED\ncurl is not allowed", first),
                Err("the check was not possible: curl is not allowed".to_owned())
            );
        }
        for (answer, text, health) in [
            ("SAME\n40%", "40%", None),
            ("40%", "40%", None),
            ("-5 degrees", "-5 degrees", None),
            ("PROBLEM\n95%", "95%", Some(Health::Problem)),
            ("CHANGED OK\n40%", "40%", Some(Health::Ok)),
        ] {
            assert_eq!(read_verdict(answer, true), changed(text, health));
        }
    }
}
