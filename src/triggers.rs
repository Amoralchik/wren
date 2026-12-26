//! Triggers: a task that she does each time something happens.
//!
//! A trigger is a command from the owner's safe list and a task. The command
//! runs once a minute, without the model. When it returns something new, one
//! job starts, with what it returned before and now.
//!
//! She suggests a trigger when the owner asks for one, and it runs only once
//! they approved it.

use std::convert::Infallible;
use std::path::Path;
use std::thread;
use std::time::Duration;

use rusqlite::{OptionalExtension, Row, params};

use crate::agent;
use crate::agent::agent_loop::Outcome;
use crate::jobs::queue::{Job, Kind, Queue, db};
use crate::notices;
use crate::spending;
use crate::watches::{duration, first_word};

const TICK: Duration = Duration::from_secs(1);
const CHECK_SECONDS: i64 = 60;
/// Between the two runs that show whether a command returns the same when
/// nothing happens.
#[cfg(not(test))]
const SECOND_LOOK: Duration = Duration::from_secs(3);
#[cfg(test)]
const SECOND_LOOK: Duration = Duration::ZERO;
/// Something that changes all the time must not use up the money.
pub const MAX_JOBS_A_DAY: u32 = 10;
/// A network can be away for a while. After this long the owner hears of it.
const FAILING_SECONDS: i64 = 30 * 60;
/// What the model answers when the task turns out to need nothing.
const NOTHING: &str = "NOTHING";

/// Runs a command of the safe list, and returns its output. A command that
/// fails is an error.
pub type Check<'a> = &'a dyn Fn(&str) -> Result<String, String>;

const COLUMNS: &str = "id, command, task, seen, unixepoch() - failing_since, told_failing, \
    (SELECT count(*) FROM jobs WHERE trigger_id = triggers.id
         AND date(created_at, 'unixepoch', 'localtime') = date('now', 'localtime')), \
    EXISTS (SELECT 1 FROM jobs WHERE trigger_id = triggers.id
         AND status IN ('queued', 'running'))";

#[derive(Debug, Clone, PartialEq)]
pub struct Trigger {
    pub id: i64,
    pub command: String,
    pub task: String,
    /// The output that was dealt with last. `None` before the first check.
    seen: Option<String>,
    /// For how many seconds the command has been failing.
    failing: Option<i64>,
    /// Whether the owner knows that it fails.
    told_failing: bool,
    jobs_today: u32,
    /// Whether a job of it is waiting or running.
    busy: bool,
}

impl Trigger {
    fn from_row(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            command: row.get(1)?,
            task: row.get(2)?,
            seen: row.get(3)?,
            failing: row.get(4)?,
            told_failing: row.get(5)?,
            jobs_today: row.get(6)?,
            busy: row.get(7)?,
        })
    }

    /// Several lines for a list.
    fn describe(&self) -> String {
        let mut lines = vec![
            format!("{}. {}", self.id, self.task.replace('\n', "\n   ")),
            format!("   when this returns something new: {}", self.command),
        ];
        if self.jobs_today > 0 {
            lines.push(format!("   jobs today: {}", self.jobs_today));
        }
        if let Some(seconds) = self.failing {
            lines.push(format!(
                "   the check has been failing for {}",
                duration(seconds)
            ));
        }
        lines.join("\n")
    }
}

/// Tries out what the model wants to suggest. Returns the command as it will
/// run, and what it returns now.
pub fn try_out(check: Check, command: &str, task: &str) -> Result<(String, String), String> {
    if task.trim().is_empty() {
        return Err("say what to do when it happens".to_owned());
    }
    let command = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let output = check(&command)?;
    thread::sleep(SECOND_LOOK);
    if check(&command)? != output {
        return Err(format!(
            "'{command}' returned something else when it ran again after a few seconds, so it \
             would start jobs all the time. Find one that changes only when it happens"
        ));
    }
    Ok((command, output))
}

/// Whether there is such a trigger already.
pub fn exists(queue: &Queue, command: &str, task: &str) -> Result<bool, String> {
    queue
        .conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM triggers WHERE command = ?1 AND task = ?2)",
            params![command, task],
            |row| row.get(0),
        )
        .map_err(db)
}

/// Adds a trigger that the owner approved. One that is there already, because
/// a crash came right after adding it, is not added again.
pub fn add(queue: &Queue, command: &str, task: &str) -> Result<String, String> {
    queue
        .conn
        .execute(
            "INSERT INTO triggers (command, task) SELECT ?1, ?2 WHERE NOT EXISTS (
                 SELECT 1 FROM triggers WHERE command = ?1 AND task = ?2)",
            params![command, task],
        )
        .map_err(db)?;
    Ok("It is on. What happens from now on counts. /triggers shows all of them.".to_owned())
}

/// Removes a trigger and its waiting job. Returns whether there was one.
pub fn remove(queue: &Queue, id: i64) -> Result<bool, String> {
    let removing = queue.writing()?;
    removing
        .execute(
            "DELETE FROM jobs WHERE trigger_id = ?1 AND status = 'queued'",
            params![id],
        )
        .map_err(db)?;
    let removed = removing
        .execute("DELETE FROM triggers WHERE id = ?1", params![id])
        .map_err(db)?;
    removing.commit().map_err(db)?;
    Ok(removed == 1)
}

fn select(queue: &Queue, condition: &str) -> Result<Vec<Trigger>, String> {
    let mut statement = queue
        .conn
        .prepare_cached(&format!(
            "SELECT {COLUMNS} FROM triggers WHERE {condition} ORDER BY id"
        ))
        .map_err(db)?;
    let triggers = statement
        .query_map([], Trigger::from_row)
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    Ok(triggers)
}

fn get(queue: &Queue, id: i64) -> Result<Option<Trigger>, String> {
    queue
        .conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM triggers WHERE id = ?1"),
            params![id],
            Trigger::from_row,
        )
        .optional()
        .map_err(db)
}

/// The list as text, for the chat and the command line.
pub fn overview(queue: &Queue) -> Result<String, String> {
    let triggers = select(queue, "true")?;
    if triggers.is_empty() {
        return Ok(
            "No triggers yet. Ask me for one, such as: when something is merged to main, \
             write a release note."
                .to_owned(),
        );
    }
    let lines: Vec<String> = triggers.iter().map(Trigger::describe).collect();
    Ok(lines.join("\n\n"))
}

/// Checks the triggers as they fall due. Returns only on an error. On its own
/// thread, since a command can take half a minute.
pub fn run(queue: &Queue, data_dir: &Path) -> Result<Infallible, String> {
    loop {
        // What happens while the money is used up is found afterwards.
        if !spending::paused(queue)? {
            tick(queue, &|command| {
                // Loaded each time, so the owner's edits to the list apply.
                agent::load_tools(data_dir).check(command)
            })?;
        }
        thread::sleep(TICK);
    }
}

/// Checks each trigger that is due, unless a job of it is still at work: that
/// one deals with its change first, and what is new by then comes after it.
fn tick(queue: &Queue, check: Check) -> Result<(), String> {
    let due = format!("checked_at <= unixepoch() - {CHECK_SECONDS}");
    for trigger in select(queue, &due)? {
        if !trigger.busy {
            // Never inside a step on the database: this can take a while.
            let output = check(&trigger.command);
            settle_check(queue, trigger.id, output)?;
        }
    }
    Ok(())
}

/// Stores what a check returned, and starts a job when that is new. All in
/// one step, so a crash can neither lose what happened nor repeat it.
fn settle_check(queue: &Queue, id: i64, output: Result<String, String>) -> Result<(), String> {
    let settling = queue.writing()?;
    // Removed while the command ran.
    let Some(trigger) = get(queue, id)? else {
        return Ok(());
    };
    settling
        .execute(
            "UPDATE triggers SET checked_at = unixepoch() WHERE id = ?1",
            params![id],
        )
        .map_err(db)?;
    match output {
        Err(error) => failed(queue, &trigger, &error)?,
        Ok(output) => {
            worked(queue, &trigger)?;
            match &trigger.seen {
                Some(seen) if *seen == output => {}
                Some(_) if trigger.jobs_today >= MAX_JOBS_A_DAY => {
                    let key = format!("trigger {id} {}", queue.today()?);
                    let text = format!(
                        "Trigger {id} started {MAX_JOBS_A_DAY} jobs today, which is the most for \
                         one day. I go on tomorrow, with all that happened until then.\n{}",
                        trigger.describe()
                    );
                    notices::tell_once(queue, &key, &text)?;
                }
                Some(seen) => {
                    settling
                        .execute(
                            // Scheduled: nobody waits for it, so it can wait for new money.
                            "INSERT INTO jobs (request, kind, trigger_id, event, scheduled)
                             VALUES (?1, ?2, ?3, ?4, 1)",
                            params![
                                trigger.task,
                                Kind::Trigger.as_str(),
                                id,
                                event(&trigger.command, seen, &output)
                            ],
                        )
                        .map_err(db)?;
                    see(queue, id, &output)?;
                }
                // What was there before the trigger does not count.
                None => see(queue, id, &output)?,
            }
        }
    }
    settling.commit().map_err(db)
}

fn see(queue: &Queue, id: i64, output: &str) -> Result<(), String> {
    queue
        .conn
        .execute(
            "UPDATE triggers SET seen = ?2 WHERE id = ?1",
            params![id, output],
        )
        .map_err(db)?;
    Ok(())
}

/// What happened, for the model.
fn event(command: &str, before: &str, now: &str) -> String {
    let or_empty = |text: &str| match text.trim_end() {
        "" => "(nothing)".to_owned(),
        text => text.to_owned(),
    };
    format!(
        "This started because a command returned something new: {command}\n\n\
         What it returned when you last dealt with it:\n{}\n\n\
         What it returns now:\n{}",
        or_empty(before),
        or_empty(now)
    )
}

/// A check that failed says nothing about what happened. The owner hears of
/// it once, when it lasts.
fn failed(queue: &Queue, trigger: &Trigger, error: &str) -> Result<(), String> {
    let tell = !trigger.told_failing
        && trigger
            .failing
            .is_some_and(|seconds| seconds >= FAILING_SECONDS);
    if tell {
        let text = format!(
            "The check of trigger {} has not worked for {}, so I cannot see whether something \
             happened. I keep trying.\n{error}\n\n{}",
            trigger.id,
            duration(trigger.failing.unwrap_or_default()),
            trigger.describe()
        );
        notices::tell(queue, &text)?;
    }
    queue
        .conn
        .execute(
            "UPDATE triggers SET failing_since = coalesce(failing_since, unixepoch()),
                                 told_failing = told_failing OR ?2
             WHERE id = ?1",
            params![trigger.id, tell],
        )
        .map_err(db)?;
    Ok(())
}

fn worked(queue: &Queue, trigger: &Trigger) -> Result<(), String> {
    if trigger.failing.is_none() {
        return Ok(());
    }
    if trigger.told_failing {
        let text = format!("The check of trigger {} works again.", trigger.id);
        notices::tell(queue, &text)?;
    }
    queue
        .conn
        .execute(
            "UPDATE triggers SET failing_since = NULL, told_failing = 0 WHERE id = ?1",
            params![trigger.id],
        )
        .map_err(db)?;
    Ok(())
}

/// Stores the result of a job that a trigger started. The owner does not hear
/// of one that had nothing to do, or whose trigger is gone.
pub fn settle(
    queue: &Queue,
    job: &Job,
    trigger_id: i64,
    result: &Result<Outcome, String>,
) -> Result<(), String> {
    let settling = queue.writing()?;
    let idle = result.as_ref().is_ok_and(|outcome| {
        // One that was cut off may not have seen everything.
        outcome.stopped.is_none() && first_word(&outcome.answer).0 == NOTHING
    });
    if idle || get(queue, trigger_id)?.is_none() {
        settling
            .execute("UPDATE jobs SET silent = 1 WHERE id = ?1", params![job.id])
            .map_err(db)?;
    }
    match result {
        Ok(outcome) => queue.finish(job.id, outcome)?,
        Err(error) => queue.fail(job.id, error)?,
    }
    settling.commit().map_err(db)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::{Check, MAX_JOBS_A_DAY, add, overview, remove, tick, try_out};
    use crate::jobs::queue::tests::{memory_queue, outcome};
    use crate::jobs::queue::{Job, Kind, Queue};
    use crate::jobs::worker::run_one;
    use crate::notices;

    fn sql(queue: &Queue, statement: &str) {
        queue.conn.execute(statement, []).expect("sql");
    }

    /// Lets a minute go by, and checks.
    fn minute(queue: &Queue, output: Result<&str, &str>) {
        sql(queue, "UPDATE triggers SET checked_at = checked_at - 60");
        let check = |_: &str| output.map(str::to_owned).map_err(str::to_owned);
        tick(queue, &check).expect("ticks");
    }

    /// Runs the waiting job, if there is one, and returns it.
    fn work(queue: &Queue, answer: Result<&str, &str>) -> Option<Job> {
        let ran = run_one(queue, Kind::Trigger, &|_| {
            answer.map(outcome).map_err(str::to_owned)
        });
        ran.expect("runs")
            .map(|(id, _)| queue.get(id).expect("get").expect("the job"))
    }

    fn with_trigger() -> Queue {
        let queue = memory_queue();
        add(&queue, "git ls-remote", "write a release note").expect("adds");
        minute(&queue, Ok("aaa"));
        queue
    }

    fn told(queue: &Queue) -> Vec<String> {
        let notices = notices::unsent(queue).expect("notices");
        for (key, _) in &notices {
            notices::mark_sent(queue, key).expect("mark");
        }
        notices.into_iter().map(|(_, text)| text).collect()
    }

    #[test]
    fn fifty_checks_start_no_job_and_one_change_starts_one() {
        let queue = with_trigger();
        for _ in 0..50 {
            minute(&queue, Ok("aaa"));
        }
        assert_eq!(work(&queue, Ok("x")), None, "nothing happened");

        minute(&queue, Ok("bbb"));
        minute(&queue, Ok("bbb"));
        let job = work(&queue, Ok("Version 2 is out.")).expect("a job");
        assert_eq!(job.request, "write a release note");
        let question = job.question();
        assert!(question.starts_with("write a release note\n"), "{question}");
        assert!(question.contains("dealt with it:\naaa\n"), "{question}");
        assert!(question.ends_with("returns now:\nbbb"), "{question}");
        let news = queue.undelivered().expect("list");
        assert_eq!((news.len(), news[0].0.id), (1, job.id));

        minute(&queue, Ok("bbb"));
        assert_eq!(work(&queue, Ok("x")), None, "done already");
    }

    #[test]
    fn what_happens_during_a_job_goes_into_one_more() {
        let queue = with_trigger();
        minute(&queue, Ok("b"));
        let ran = run_one(&queue, Kind::Trigger, &|_| {
            for output in ["c", "d", "e"] {
                minute(&queue, Ok(output));
            }
            Ok(outcome("note"))
        });
        assert!(ran.expect("runs").is_some());
        minute(&queue, Ok("e"));
        let job = work(&queue, Ok("note")).expect("one more");
        assert!(job.question().contains("dealt with it:\nb\n"));
        assert!(job.question().ends_with("returns now:\ne"));
        minute(&queue, Ok("e"));
        assert_eq!(work(&queue, Ok("x")), None);
    }

    #[test]
    fn a_job_with_nothing_to_do_or_without_its_trigger_is_silent() {
        let queue = with_trigger();
        minute(&queue, Ok("b"));
        work(&queue, Ok("NOTHING\nOnly a direct push.")).expect("a job");
        assert!(queue.undelivered().expect("list").is_empty());

        minute(&queue, Ok("c"));
        let failed = work(&queue, Err("model is down")).expect("a job");
        assert_eq!(queue.undelivered().expect("list").len(), 1);
        queue.mark_delivered(failed.id).expect("mark");
        assert!(failed.retry_hint().is_some());

        minute(&queue, Ok("d"));
        let ran = run_one(&queue, Kind::Trigger, &|_| {
            assert!(remove(&queue, 1).expect("removes"));
            Ok(outcome("note"))
        });
        assert!(ran.expect("runs").is_some());
        assert!(queue.undelivered().expect("list").is_empty());
        assert!(!remove(&queue, 1).expect("nothing left"));
        assert!(overview(&queue).expect("list").starts_with("No triggers"));
    }

    #[test]
    fn a_failing_check_starts_nothing_and_is_told_once_when_it_lasts() {
        let queue = with_trigger();
        minute(&queue, Err("no network"));
        assert!(told(&queue).is_empty(), "one can be a hiccup");
        sql(
            &queue,
            "UPDATE triggers SET failing_since = failing_since - 1800",
        );
        minute(&queue, Err("no network"));
        minute(&queue, Err("no network"));
        let news = told(&queue);
        assert_eq!(news.len(), 1, "{news:?}");
        assert!(news[0].contains("no network"), "{news:?}");
        assert_eq!(work(&queue, Ok("x")), None);

        // What happened meanwhile is found, compared with before the failure.
        minute(&queue, Ok("bbb"));
        assert_eq!(told(&queue), ["The check of trigger 1 works again."]);
        let job = work(&queue, Ok("note")).expect("a job");
        assert!(job.question().contains("dealt with it:\naaa\n"));
    }

    #[test]
    fn the_jobs_of_a_day_are_limited() {
        let queue = with_trigger();
        for run in 0..MAX_JOBS_A_DAY {
            minute(&queue, Ok(&format!("run {run}")));
            work(&queue, Ok("NOTHING")).expect("a job");
        }
        for _ in 0..3 {
            minute(&queue, Ok("one more"));
        }
        assert_eq!(work(&queue, Ok("x")), None);
        assert_eq!(told(&queue).len(), 1);

        sql(&queue, "UPDATE jobs SET created_at = created_at - 86400");
        minute(&queue, Ok("the next day"));
        let job = work(&queue, Ok("note")).expect("a job");
        assert!(job.question().contains("dealt with it:\nrun 9\n"));
    }

    #[test]
    fn a_job_waits_for_new_money() {
        let queue = with_trigger();
        minute(&queue, Ok("b"));
        assert_eq!(queue.claim_asked_for(Kind::Trigger), Ok(None));
        assert!(queue.claim_next(Kind::Trigger).expect("claim").is_some());
    }

    #[test]
    fn only_a_steady_command_that_works_can_be_suggested() {
        let steady: Check = &|command| Ok(format!("output of {command}"));
        assert_eq!(
            try_out(steady, " git  ls-remote ", "task"),
            Ok((
                "git ls-remote".to_owned(),
                "output of git ls-remote".to_owned()
            ))
        );
        assert!(try_out(steady, "x", " ").is_err());
        assert!(try_out(&|_| Err("not on the list".to_owned()), "x", "task").is_err());
        let runs = RefCell::new(0);
        let restless: Check = &|_| {
            *runs.borrow_mut() += 1;
            Ok(runs.borrow().to_string())
        };
        assert!(try_out(restless, "uptime", "task").is_err());
    }

    #[test]
    fn approving_twice_adds_one() {
        let queue = with_trigger();
        add(&queue, "git ls-remote", "write a release note").expect("adds");
        let list = overview(&queue).expect("list");
        assert!(list.starts_with("1. write a release note\n"), "{list}");
        assert!(!list.contains("\n2. "), "{list}");
    }
}
