//! Watches: checks on a schedule that stay silent until something changes.
//!
//! A watch keeps what the owner was last told. Every check is a job that
//! compares the present with that, not with the check before it, so a slow
//! drift is noticed too.

pub mod schedule;

use std::convert::Infallible;
use std::path::Path;
use std::thread;
use std::time::Duration;

use rusqlite::{OptionalExtension, Row, params};

use crate::agent::agent_loop::Outcome;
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

const COLUMNS: &str = "id, request, schedule, state, failures, checked_minute, \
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
    /// Local time, as `YYYY-MM-DD HH:MM:SS`.
    pub last_check: Option<String>,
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
            last_check: row.get(6)?,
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

    let checked = result.as_ref().map_err(Clone::clone).and_then(|outcome| {
        let (changed, text) = read_verdict(&outcome.answer, first)?;
        Ok((outcome, changed, text))
    });
    let mut speak = false;
    match checked {
        Ok((outcome, changed, text)) => {
            let mut answer = outcome.answer.clone();
            if changed {
                speak = true;
                answer = if first {
                    format!("Watching from now on. This is how it is:\n{text}")
                } else {
                    text.clone()
                };
                settling
                    .execute(
                        "UPDATE watches SET state = ?2 WHERE id = ?1",
                        params![watch_id, text],
                    )
                    .map_err(db)?;
            } else if failures >= FAILURES_TO_TELL {
                speak = true;
                "The checks work again, and nothing has changed.".clone_into(&mut answer);
            }
            set_failures(queue, watch_id, 0)?;
            queue.finish(
                job.id,
                &Outcome {
                    answer,
                    turns: outcome.turns,
                    cost_usd: outcome.cost_usd,
                    stopped: outcome.stopped.clone(),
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

/// Reads `SAME`, `CHANGED` or `FAILED` from the first line, and the text
/// after it. `FAILED` is an error, like a check that did not run at all.
/// The first check has nothing to compare, so its state is always news.
fn read_verdict(answer: &str, first: bool) -> Result<(bool, String), String> {
    let answer = answer.trim();
    // Models like to dress the word up, as in "**CHANGED**:".
    let start = answer.trim_start_matches(|c: char| !c.is_alphanumeric());
    let length = start
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(start.len());
    let (word, rest) = start.split_at(length);
    let changed = match word {
        "SAME" | "UNCHANGED" => Some(false),
        "CHANGED" => Some(true),
        _ => None,
    };
    let text = match changed {
        Some(_) => rest
            .trim_start_matches(|c: char| c.is_whitespace() || "*:.`_#-".contains(c))
            .to_owned(),
        None => answer.to_owned(),
    };
    if word == "FAILED" {
        let reason = rest.trim_start_matches(|c: char| !c.is_alphanumeric());
        return Err(format!("the check was not possible: {reason}"));
    }
    match changed {
        Some(false) if !first => Ok((false, text)),
        _ if text.is_empty() => Err("the check gave no result".to_owned()),
        None if !first => Err(format!(
            "the check did not say SAME or CHANGED: {}",
            crate::agent::truncate(answer, 200)
        )),
        _ => Ok((true, text)),
    }
}

/// Deletes all but the latest silent checks, so a watch that runs for years
/// does not fill the disk. Returns the IDs of the deleted jobs.
fn forget_old_checks(queue: &Queue) -> Result<Vec<i64>, String> {
    let mut statement = queue
        .conn
        .prepare_cached(
            "DELETE FROM jobs WHERE id IN (
                 SELECT id FROM (
                     SELECT id, row_number() OVER (PARTITION BY watch_id ORDER BY id DESC) AS place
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
        KEPT_CHECKS, add, enqueue_check, forget_old_checks, list, local_minute, read_verdict,
        remove, tick,
    };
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

    #[test]
    fn verdicts() {
        let same = (false, String::new());
        assert_eq!(read_verdict("SAME", false), Ok(same.clone()));
        assert_eq!(read_verdict("`UNCHANGED`", false).map(|v| v.0), Ok(false));
        assert_eq!(
            read_verdict("CHANGED: now 91%", false),
            Ok((true, "now 91%".to_owned()))
        );
        assert!(read_verdict("CHANGED", false).is_err());
        assert!(read_verdict("Changed files are fine", false).is_err());
        assert!(read_verdict("", true).is_err());
        for first in [true, false] {
            assert_eq!(
                read_verdict("FAILED\ncurl is not allowed", first),
                Err("the check was not possible: curl is not allowed".to_owned())
            );
        }
        assert_eq!(
            read_verdict("SAME\n40%", true),
            Ok((true, "40%".to_owned()))
        );
        assert_eq!(read_verdict("40%", true), Ok((true, "40%".to_owned())));
    }
}
