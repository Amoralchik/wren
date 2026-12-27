//! The worker: runs one job at a time, and keeps a log file per job.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(test)]
use super::queue::Kind;
use super::queue::{Job, Queue, is_busy};
use crate::agent::agent_loop::{Outcome, Progress};
use crate::{triggers, watches};

/// Before a result is stored again that the busy database did not take.
const STORE_RETRY: Duration = Duration::from_millis(500);

/// Runs a job that was claimed, and stores its result. Returns whether it
/// is done.
pub fn run(
    queue: &Queue,
    job: &Job,
    run: &dyn Fn(&Job) -> Result<Outcome, String>,
) -> Result<bool, String> {
    let result = run(job);
    loop {
        let stored = match (&result, job.watch_id, job.trigger_id) {
            (_, Some(watch_id), _) => watches::settle(queue, job, watch_id, &result),
            (_, _, Some(trigger_id)) => triggers::settle(queue, job, trigger_id, &result),
            (Ok(outcome), ..) if outcome.waits => queue.set_aside(job.id),
            (Ok(outcome), ..) => queue.finish(job.id, outcome),
            (Err(error), ..) => queue.fail(job.id, error),
        };
        match stored {
            // The work is done and paid for, so it is worth waiting.
            Err(error) if is_busy(&error) => {
                eprintln!("job {}: {error}; storing the result again", job.id);
                thread::sleep(STORE_RETRY);
            }
            stored => return stored.map(|()| result.is_ok_and(|outcome| !outcome.waits)),
        }
    }
}

/// Runs the next queued job of this kind, if there is one. Returns its ID
/// and whether it succeeded.
#[cfg(test)]
pub fn run_one(
    queue: &Queue,
    kind: Kind,
    step: &dyn Fn(&Job) -> Result<Outcome, String>,
) -> Result<Option<(i64, bool)>, String> {
    let Some(job) = queue.claim_next(kind)? else {
        return Ok(None);
    };
    Ok(Some((job.id, run(queue, &job, step)?)))
}

/// Where a job's log lives: `<data>/jobs/<id>/log`.
pub fn log_path(data_dir: &Path, job_id: i64) -> PathBuf {
    job_file(data_dir, job_id, "log")
}

/// Where an investigation's report is saved.
pub fn report_path(data_dir: &Path, job_id: i64) -> PathBuf {
    job_file(data_dir, job_id, "report.md")
}

fn progress_path(data_dir: &Path, job_id: i64) -> PathBuf {
    job_file(data_dir, job_id, "progress.json")
}

fn job_file(data_dir: &Path, job_id: i64, name: &str) -> PathBuf {
    data_dir.join("jobs").join(job_id.to_string()).join(name)
}

/// The tool calls of a job, oldest first, such as `shell {"command":"df"}`.
pub fn tool_calls(data_dir: &Path, job_id: i64) -> Vec<String> {
    let log = std::fs::read(log_path(data_dir, job_id)).unwrap_or_default();
    String::from_utf8_lossy(&log)
        .lines()
        .filter_map(|line| line.split_once(' ')?.1.strip_prefix("tool "))
        .map(str::to_owned)
        .collect()
}

/// What an investigation noted down, for looking back on it.
pub fn load_notes(data_dir: &Path, job_id: i64) -> String {
    std::fs::read_to_string(job_file(data_dir, job_id, "notes.md")).unwrap_or_default()
}

/// Adds one entry to a job's `notes.md`.
pub fn note(data_dir: &Path, job_id: i64, text: &str) -> Result<(), String> {
    append(
        &job_file(data_dir, job_id, "notes.md"),
        &format!("- {text}"),
    )
    .map_err(|error| format!("could not save the note: {error}"))
}

/// Saves how far a job is, so it can go on after a restart.
pub fn save_progress(data_dir: &Path, job_id: i64, progress: &Progress) -> Result<(), String> {
    let text = serde_json::to_string(progress).map_err(|error| error.to_string())?;
    replace(&progress_path(data_dir, job_id), &text)
        .map_err(|error| format!("could not save the progress of job {job_id}: {error}"))
}

/// The saved progress of a job. Without any, it starts from the beginning.
pub fn load_progress(data_dir: &Path, job_id: i64) -> Option<Progress> {
    let text = std::fs::read_to_string(progress_path(data_dir, job_id)).ok()?;
    serde_json::from_str(&text).ok()
}

/// Cleans up after a finished job. A failed one keeps its progress, so it can
/// be tried again.
pub fn drop_progress(data_dir: &Path, job_id: i64) {
    let _ = std::fs::remove_file(progress_path(data_dir, job_id));
}

/// Deletes the folder of a job that is no longer in the queue.
pub fn remove_files(data_dir: &Path, job_id: i64) {
    let _ = std::fs::remove_dir_all(data_dir.join("jobs").join(job_id.to_string()));
}

/// Writes an investigation's `report.md`.
pub fn save_report(data_dir: &Path, job: &Job, outcome: &Outcome) -> Result<(), String> {
    let stopped = outcome
        .stopped
        .as_ref()
        .map(|reason| format!("\n\n_Stopped early: {reason}_"))
        .unwrap_or_default();
    let text = format!(
        "# Job {}\n\n> {}\n\n{}{stopped}\n",
        job.id,
        job.request.replace('\n', "\n> "),
        outcome.answer.trim()
    );
    replace(&report_path(data_dir, job.id), &text)
        .map_err(|error| format!("could not save the report of job {}: {error}", job.id))
}

/// Replaces a file as a whole, so a crash cannot leave half of it.
pub fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let new = path.with_extension("new");
    let mut file = std::fs::File::create(&new)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&new, path)
}

pub fn append(path: &Path, line: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{line}")
}

/// Appends one timestamped line to a job's log. A log that cannot be
/// written must not fail the job, so problems only go to stderr.
pub fn log(data_dir: &Path, job_id: i64, line: &str) {
    let path = log_path(data_dir, job_id);
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let line = format!("{seconds} {}", line.replace('\n', "\\n"));
    if let Err(error) = append(&path, &line) {
        eprintln!("wren: could not write '{}': {error}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{log, log_path, run_one};
    use crate::jobs::queue::Kind;
    use crate::jobs::queue::tests::{memory_queue, outcome};
    use crate::jobs::queue::{DONE, FAILED, Queue, is_busy};

    #[test]
    fn runs_a_queued_job_and_stores_the_answer() {
        let queue = memory_queue();
        let id = queue.enqueue("disk?", Kind::Ask).expect("enqueue");

        let ran = run_one(&queue, Kind::Ask, &|job| {
            Ok(outcome(&format!("answer to {}", job.request)))
        });
        assert_eq!(ran, Ok(Some((id, true))));

        let job = queue.get(id).expect("get").expect("the job");
        assert_eq!(job.status, DONE);
        assert_eq!(job.answer.as_deref(), Some("answer to disk?"));
    }

    #[test]
    fn a_failing_job_is_marked_failed_and_the_worker_carries_on() {
        let queue = memory_queue();
        let bad = queue.enqueue("bad", Kind::Ask).expect("enqueue");
        let good = queue.enqueue("good", Kind::Ask).expect("enqueue");

        let run = |job: &crate::jobs::queue::Job| {
            if job.request == "bad" {
                Err("model is down".to_owned())
            } else {
                Ok(outcome("fine"))
            }
        };
        assert_eq!(run_one(&queue, Kind::Ask, &run), Ok(Some((bad, false))));
        assert_eq!(run_one(&queue, Kind::Ask, &run), Ok(Some((good, true))));
        assert_eq!(run_one(&queue, Kind::Ask, &run), Ok(None));

        assert_eq!(queue.get(bad).expect("get").expect("job").status, FAILED);
        assert_eq!(queue.get(good).expect("get").expect("job").status, DONE);
    }

    #[test]
    fn a_job_interrupted_by_a_restart_still_finishes_after_it() {
        let queue = memory_queue();
        let id = queue.enqueue("long one", Kind::Ask).expect("enqueue");

        // First daemon: claims the job, then dies before finishing it.
        queue.claim_next(Kind::Ask).expect("claim");

        // Second daemon: recovers at startup, then runs it to the end.
        queue.recover_interrupted().expect("recover");
        assert_eq!(
            run_one(&queue, Kind::Ask, &|_| Ok(outcome("finished"))),
            Ok(Some((id, true)))
        );

        let job = queue.get(id).expect("get").expect("the job");
        assert_eq!(job.status, DONE);
        assert_eq!(job.attempts, 2);
    }

    #[test]
    fn a_result_waits_for_a_busy_database() {
        let dir = std::env::temp_dir().join(format!("wren-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let open = || {
            let queue = Queue::open(&crate::database_path(&dir)).expect("open");
            queue.conn.busy_timeout(Duration::ZERO).expect("set");
            queue
        };
        let (queue, other) = (open(), open());
        let id = queue.enqueue("disk?", Kind::Ask).expect("enqueue");
        let job = queue.claim_next(Kind::Ask).expect("claim").expect("a job");
        let (locked, wait) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                let writing = other.writing().expect("lock");
                locked.send(()).expect("send");
                std::thread::sleep(Duration::from_millis(300));
                drop(writing);
            });
            wait.recv().expect("receive");
            assert!(is_busy(&queue.fail(id, "x").expect_err("busy")));
            let ran = super::run(&queue, &job, &|_| Ok(outcome("40%")));
            assert_eq!(ran, Ok(true));
        });
        assert_eq!(queue.get(id).expect("get").expect("job").status, DONE);
        drop(queue);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn log_lines_are_appended_one_per_line() {
        let data_dir = std::env::temp_dir().join(format!("wren-log-test-{}", std::process::id()));
        log(&data_dir, 7, "started");
        log(&data_dir, 7, "two\nlines");

        let text = std::fs::read_to_string(log_path(&data_dir, 7)).expect("the log file");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].ends_with(" started"));
        assert!(lines[1].ends_with(" two\\nlines"));

        std::fs::remove_dir_all(&data_dir).expect("clean up");
    }
}
