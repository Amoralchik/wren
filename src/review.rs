//! The environment review: once a week she reads her journal, looks over the
//! server, and suggests improvements to it and to how things are deployed.

use std::path::Path;

use rusqlite::params;

use crate::jobs::queue::{Job, Kind, Queue, db};
use crate::watches::schedule::Schedule;
use crate::{memory, settings, suggestions};

/// What a review looks at, unless the owner says something else.
pub const REQUEST: &str = "Review the server and how things are deployed on it";
/// Monday morning.
pub const DEFAULT_SCHEDULE: &str = "0 9 * * 1";
const OFF: &str = "off";
const DAYS: u32 = 7;

/// When reviews run, or `None` when the owner turned them off.
pub fn parse_schedule(text: &str) -> Result<Option<Schedule>, String> {
    if text.eq_ignore_ascii_case(OFF) {
        return Ok(None);
    }
    Schedule::parse(text).map(Some)
}

pub fn schedule() -> Result<Option<Schedule>, String> {
    let text = settings::get("WREN_REVIEW").unwrap_or_else(|| DEFAULT_SCHEDULE.to_owned());
    parse_schedule(&text).map_err(|error| format!("WREN_REVIEW: {error}"))
}

/// Queues a review when one is due. A week without any job is skipped: there
/// is nothing new to learn from it.
pub fn tick(queue: &Queue, data_dir: &Path, schedule: &Schedule, now: i64) -> Result<(), String> {
    let checked: i64 = queue
        .conn
        .query_row("SELECT checked_minute FROM review", [], |row| row.get(0))
        .map_err(db)?;
    if !schedule.due(checked, now) {
        return Ok(());
    }
    // One step, so a crash can neither skip this review nor repeat it.
    let checking = queue.writing()?;
    checking
        .execute("UPDATE review SET checked_minute = ?1", params![now])
        .map_err(db)?;
    let busy: bool = checking
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM jobs
             WHERE kind = 'review' AND status IN ('queued', 'running'))",
            [],
            |row| row.get(0),
        )
        .map_err(db)?;
    if !busy && !recent_jobs(queue, data_dir)?.is_empty() {
        checking
            .execute(
                "INSERT INTO jobs (request, kind, scheduled) VALUES (?1, ?2, 1)",
                params![REQUEST, Kind::Review.as_str()],
            )
            .map_err(db)?;
    }
    checking.commit().map_err(db)
}

fn recent_jobs(queue: &Queue, data_dir: &Path) -> Result<String, String> {
    let since: String = queue
        .conn
        .query_row(
            "SELECT date('now', ?1)",
            params![format!("-{DAYS} days")],
            |row| row.get(0),
        )
        .map_err(db)?;
    Ok(memory::journal_since(data_dir, &since))
}

/// What the model gets to work with.
pub fn question(queue: &Queue, data_dir: &Path, job: &Job) -> Result<String, String> {
    let or_none = |text: String| {
        if text.is_empty() {
            "(none)".to_owned()
        } else {
            text
        }
    };
    let not_accepted: Vec<String> = suggestions::not_accepted(queue)?
        .iter()
        .map(suggestions::Suggestion::summary)
        .collect();
    Ok(format!(
        "{}\n\nYour jobs of the last {DAYS} days, from the journal:\n{}\n\n\
         Suggested before and not accepted, or still waiting. Do not repeat these:\n{}",
        job.request,
        or_none(recent_jobs(queue, data_dir)?),
        or_none(not_accepted.join("\n"))
    ))
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_SCHEDULE, REQUEST, parse_schedule, question, tick};
    use crate::jobs::queue::Kind;
    use crate::jobs::queue::tests::{memory_queue, outcome};
    use crate::memory::journal;

    #[test]
    fn schedules() {
        assert!(parse_schedule(DEFAULT_SCHEDULE).expect("fine").is_some());
        assert_eq!(parse_schedule("Off"), Ok(None));
        assert!(parse_schedule("weekly").is_err());
    }

    #[test]
    fn runs_when_due_unless_there_is_nothing_to_review() {
        let dir = std::env::temp_dir().join(format!("wren-review-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let queue = memory_queue();
        let schedule = parse_schedule("every 1h").expect("fine").expect("on");
        let start = 60 * 1_000_000;
        queue
            .conn
            .execute("UPDATE review SET checked_minute = ?1", [start])
            .expect("set");
        let mut now = start;
        let mut claimed = |minutes: i64| {
            now += minutes;
            tick(&queue, &dir, &schedule, now).expect("ticks");
            queue.claim_next(Kind::Review).expect("claim")
        };
        assert_eq!(claimed(60), None, "no jobs yet");

        let id = queue
            .enqueue("how full is the disk?", Kind::Ask)
            .expect("enqueue");
        queue.finish(id, &outcome("40% full")).expect("finish");
        let job = queue.get(id).expect("get").expect("the job");
        journal(&dir, &job).expect("writes");
        assert_eq!(claimed(59), None, "not due");
        let review = claimed(1).expect("due");
        let asked = question(&queue, &dir, &review).expect("asks");
        assert!(
            asked.contains("how full is the disk? -> 40% full"),
            "{asked}"
        );
        assert!(asked.ends_with("(none)"), "{asked}");
        assert_eq!(claimed(60), None, "one is still running");

        // Its report goes to the chat, though no message asked for it.
        queue
            .finish(review.id, &outcome("all well"))
            .expect("finish");
        let undelivered = queue.undelivered().expect("list");
        assert_eq!(undelivered.len(), 1);
        assert_eq!(undelivered[0].1, None);

        // While the money is used up, only a review the owner asked for runs,
        // to tell them so. The other one waits.
        now += 60;
        tick(&queue, &dir, &schedule, now).expect("ticks");
        assert_eq!(queue.claim_asked_for(Kind::Review), Ok(None));
        let asked = queue.enqueue("the backups", Kind::Review).expect("enqueue");
        let claimed = queue.claim_asked_for(Kind::Review).expect("claim");
        assert_eq!(claimed.map(|job| job.id), Some(asked));
        let waited = queue.claim_next(Kind::Review).expect("claim").expect("it");
        assert_eq!(waited.request, REQUEST);
        // Tried again by the owner, who now waits for it.
        queue.fail(waited.id, "no key").expect("fail");
        assert_eq!(queue.retry(waited.id), Ok(true));
        assert!(
            queue
                .claim_asked_for(Kind::Review)
                .expect("claim")
                .is_some()
        );
        std::fs::remove_dir_all(&dir).expect("clean up");
    }
}
