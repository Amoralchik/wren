//! The long-running process: one lane of work per kind of job, the
//! scheduler of the watches, the checks of the triggers, looking back on finished jobs, and two threads
//! for the channel.

use std::convert::Infallible;
use std::fs::{File, TryLockError};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::access;
use crate::agent::Agent;
use crate::agent::agent_loop::{Outcome, Progress, Purse};
use crate::backup;
use crate::channel::telegram::Telegram;
use crate::heartbeat::Heartbeat;
use crate::jobs::queue::{Job, Kind, Queue, is_busy};
use crate::jobs::worker;
use crate::memory;
use crate::notices;
use crate::opening;
use crate::review;
use crate::skills;
use crate::spending::{self, Limits};
use crate::suggestions::{self, Target};
use crate::triggers;
use crate::watches;

/// Option for a daemon that `wren ui` starts, see `stop_with_window`.
pub const UNTIL_STDIN_CLOSES: &str = "--until-stdin-closes";
const IDLE_WAIT: Duration = Duration::from_secs(1);
/// Before a failed backup is tried again.
const BACKUP_RETRY: Duration = Duration::from_hours(1);

/// Ends this process when its standard input closes. The window that started
/// it holds the other end, and the system closes that however the window ends:
/// also when its terminal is closed or it crashes, and it cannot clean up.
pub fn stop_with_window() {
    thread::spawn(|| {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        std::process::exit(0);
    });
}

/// Runs until the process is stopped. Returns only on a fatal error.
pub fn run(data_dir: &Path) -> Result<Infallible, String> {
    let agent = Agent::from_settings(data_dir)?;
    Limits::from_settings()?;
    let telegram = Telegram::from_settings(data_dir)?;
    let queue = Queue::open(&crate::database_path(data_dir))?;
    let _lock = lock(data_dir)?;

    let recovered = queue.recover_interrupted()?;
    eprintln!("wren daemon started ({recovered} interrupted job(s) recovered)");
    suggestions::finish_cut_off(&queue, data_dir);
    if let Err(error) = opening::request(&queue, data_dir) {
        eprintln!("wren: {error}");
    }
    let telegram = telegram.map(Arc::new);
    match &telegram {
        Some(telegram) => start_channel(telegram, data_dir)?,
        None => eprintln!("telegram is not set up; jobs come from the command line only"),
    }

    for kind in [Kind::Investigate, Kind::Watch, Kind::Review, Kind::Trigger] {
        let agent = Agent::from_settings(data_dir)?;
        spawn(data_dir, move |queue, data_dir| {
            work(kind, queue, &agent, data_dir)
        })?;
    }
    let reviews = review::schedule()?;
    spawn(data_dir, move |queue, data_dir| {
        watches::run(queue, data_dir, reviews.as_ref())
    })?;
    spawn(data_dir, move |queue, data_dir| {
        look_after(queue, data_dir, telegram.as_deref())
    })?;
    spawn(data_dir, triggers::run)?;
    let reflecting = Agent::from_settings(data_dir)?;
    spawn(data_dir, move |queue, data_dir| {
        look_back(queue, &reflecting, data_dir)
    })?;
    keep_going(|| work(Kind::Ask, &queue, &agent, data_dir))
}

/// Runs a loop again when it ended only because the database was busy for a
/// long time. That is no reason to cut off the work of every other lane.
fn keep_going(run: impl Fn() -> Result<Infallible, String>) -> Result<Infallible, String> {
    loop {
        match run() {
            Err(error) if is_busy(&error) => {
                eprintln!("wren: {error}; trying again");
                thread::sleep(IDLE_WAIT);
            }
            ended => return ended,
        }
    }
}

/// Runs a loop on its own thread, with its own database connection.
fn spawn(
    data_dir: &Path,
    run: impl Fn(&Queue, &Path) -> Result<Infallible, String> + Send + 'static,
) -> Result<(), String> {
    let queue = Queue::open(&crate::database_path(data_dir))?;
    let data_dir = data_dir.to_owned();
    thread::spawn(move || {
        let Err(error) = keep_going(|| run(&queue, &data_dir));
        // Without this part she is only half there, so start over as a whole.
        eprintln!("wren: {error}");
        std::process::exit(1);
    });
    Ok(())
}

/// Makes the daily backup, and gives the outside monitor its sign of life.
fn look_after(
    queue: &Queue,
    data_dir: &Path,
    telegram: Option<&Telegram>,
) -> Result<Infallible, String> {
    let mut heartbeat = Heartbeat::from_settings();
    let mut next_backup = Instant::now();
    loop {
        if Instant::now() >= next_backup && backup::is_due(queue, data_dir)? {
            match backup::make(queue, data_dir) {
                Ok(name) => eprintln!("backup {name} made"),
                Err(error) => {
                    eprintln!("wren: {error}");
                    next_backup = Instant::now() + BACKUP_RETRY;
                    // Once a day is enough to hear about it.
                    let today = queue.today()?;
                    let text = format!(
                        "I could not make today's backup: {error}. I try again every hour."
                    );
                    notices::tell_once(queue, &format!("backup {today}"), &text)?;
                }
            }
        }
        access::expire(queue, data_dir)?;
        if let Some(heartbeat) = &mut heartbeat {
            heartbeat.beat(queue, telegram.is_none_or(Telegram::is_connected));
        }
        thread::sleep(IDLE_WAIT);
    }
}

/// One lane of work: runs jobs of one kind, one at a time. Separate lanes
/// keep a long investigation from holding up quick questions.
fn work(kind: Kind, queue: &Queue, agent: &Agent, data_dir: &Path) -> Result<Infallible, String> {
    loop {
        let Some(job) = claim(kind, queue)? else {
            thread::sleep(IDLE_WAIT);
            continue;
        };
        let succeeded = worker::run(queue, &job, &|job| run_job(queue, agent, data_dir, job))?;
        // Only now that the result is stored.
        if succeeded {
            worker::drop_progress(data_dir, job.id);
        }
    }
}

/// Nobody waits for a check, a scheduled review or a trigger, so they can wait for new
/// money. The owner hears at once why anything they asked for cannot run.
fn claim(kind: Kind, queue: &Queue) -> Result<Option<Job>, String> {
    if matches!(kind, Kind::Watch | Kind::Review | Kind::Trigger) && spending::paused(queue)? {
        queue.claim_asked_for(kind)
    } else {
        queue.claim_next(kind)
    }
}

/// Writes finished jobs to the journal, and asks the model what is worth
/// remembering. On its own thread, so no answer has to wait for it.
fn look_back(queue: &Queue, agent: &Agent, data_dir: &Path) -> Result<Infallible, String> {
    loop {
        if spending::paused(queue)? {
            thread::sleep(IDLE_WAIT);
            continue;
        }
        let Some(job) = queue.next_to_reflect()? else {
            thread::sleep(IDLE_WAIT);
            continue;
        };
        // Whatever goes wrong here, the job itself is done.
        if let Err(error) = reflect(queue, agent, data_dir, &job) {
            worker::log(data_dir, job.id, &format!("could not look back: {error}"));
        }
    }
}

/// Why nothing may be spent now. Settings or sums that cannot be read are a
/// reason too: spending without a limit is worse than stopping.
fn closed(queue: &Queue) -> Option<String> {
    match Limits::from_settings().and_then(|limits| spending::reached(queue, limits)) {
        Ok(reached) => reached.map(|reached| reached.reason),
        Err(error) => Some(format!("could not check the spending limits: {error}")),
    }
}

/// Counts a model call. When that fails, the check before the next call most
/// likely fails as well and stops the job.
fn spent(queue: &Queue, data_dir: &Path, job: &Job, looking_back: bool, cost: Option<f64>) {
    if let Err(error) = spending::record(queue, job, looking_back, cost) {
        let line = format!("could not count ${:.4}: {error}", cost.unwrap_or(0.0));
        eprintln!("job {}: {line}", job.id);
        worker::log(data_dir, job.id, &line);
    }
}

fn reflect(queue: &Queue, agent: &Agent, data_dir: &Path, job: &Job) -> Result<(), String> {
    memory::journal(data_dir, job)?;
    let not_accepted: Vec<String> = suggestions::not_accepted(queue)?
        .into_iter()
        .map(|suggestion| suggestion.summary())
        .collect();
    let earlier = queue.earlier_in_chat(job.id, &|id| worker::load_notes(data_dir, id))?;
    let outcome = agent.reflect(
        job,
        &earlier,
        &not_accepted.join("\n"),
        &Purse {
            closed: &|| closed(queue),
            spent: &|cost| spent(queue, data_dir, job, true, cost),
        },
    )?;

    let (skills, rest) = skills::read_suggestions(&outcome.answer);
    let facts = memory::read_suggestions(&rest);
    let found: Vec<(Target, String)> = facts
        .into_iter()
        .map(|(file, change)| (Target::Memory(file), change))
        .chain(
            skills
                .into_iter()
                .map(|(name, text)| (Target::Skill(name), text)),
        )
        .collect();
    worker::log(
        data_dir,
        job.id,
        &format!(
            "looked back for ${:.4}, {} suggestion(s)",
            outcome.cost_usd,
            found.len()
        ),
    );
    for (target, change) in found {
        if let Err(error) = suggestions::suggest(queue, data_dir, &target, &change) {
            let line = format!("left out a suggestion for {}: {error}", target.label());
            worker::log(data_dir, job.id, &line);
        }
    }
    Ok(())
}

/// What the model gets to answer.
fn question(queue: &Queue, data_dir: &Path, job: &Job) -> Result<String, String> {
    if job.kind == Kind::Review {
        return review::question(queue, data_dir, job);
    }
    let Some(watch_id) = job.watch_id else {
        return Ok(job.question());
    };
    watches::get(queue, watch_id)?
        .map(|watch| watch.question())
        .ok_or_else(|| "the watch was removed".to_owned())
}

fn run_job(queue: &Queue, agent: &Agent, data_dir: &Path, job: &Job) -> Result<Outcome, String> {
    let log = |line: &str| {
        eprintln!("job {}: {line}", job.id);
        worker::log(data_dir, job.id, line);
    };
    log(&format!("started (attempt {})", job.attempts));

    // Trouble with saving costs work after a restart, but not the job itself.
    let save = |progress: &Progress| {
        let saved = worker::save_progress(data_dir, job.id, progress)
            .and_then(|()| queue.progressed(job.id, progress.turns, progress.cost_usd));
        if let Err(error) = saved {
            log(&error);
        }
    };
    let result = question(queue, data_dir, job).and_then(|question| {
        // A check that a restart cut off goes on with the model instead.
        if let Some(watch_id) = job.watch_id
            && worker::load_progress(data_dir, job.id).is_none()
            && agent.still_the_same(job, &watches::looks_of_today(queue, watch_id)?)
        {
            log("everything looks as it did, so the model was not asked");
            return Ok(watches::unchanged());
        }
        let earlier = queue.earlier_in_chat(job.id, &|id| worker::load_notes(data_dir, id))?;
        let purse = Purse {
            closed: &|| closed(queue),
            spent: &|cost| spent(queue, data_dir, job, false, cost),
        };
        agent.run(job, &question, &earlier, &queue.now()?, &save, &purse)
    });

    match &result {
        Ok(outcome) if outcome.waits => log("waits for the owner's answer"),
        Ok(outcome) => {
            if job.kind.is_long()
                && let Err(error) = worker::save_report(data_dir, job, outcome)
            {
                log(&error);
            }
            log(&format!(
                "done in {} turn(s), ${:.4}{}",
                outcome.turns,
                outcome.cost_usd,
                outcome
                    .stopped
                    .as_ref()
                    .map(|reason| format!(", stopped early: {reason}"))
                    .unwrap_or_default()
            ));
        }
        Err(error) => log(&format!("failed: {error}")),
    }
    result
}

/// Makes sure only one daemon uses the data folder: a second one would take
/// the first one's running job for an interrupted one and run it again.
pub fn lock(data_dir: &Path) -> Result<File, String> {
    let path = data_dir.join("daemon.lock");
    let file = File::create(&path)
        .map_err(|error| format!("could not create '{}': {error}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(format!(
            "another daemon is already running on '{}'",
            data_dir.display()
        )),
        Err(TryLockError::Error(error)) => {
            Err(format!("could not lock '{}': {error}", path.display()))
        }
    }
}

/// Whether a daemon is working on this data folder right now.
pub fn is_running(data_dir: &Path) -> bool {
    File::open(data_dir.join("daemon.lock"))
        .is_ok_and(|file| matches!(file.try_lock(), Err(TryLockError::WouldBlock)))
}

fn start_channel(telegram: &Arc<Telegram>, data_dir: &Path) -> Result<(), String> {
    let database = crate::database_path(data_dir);
    let (incoming, outgoing) = (Queue::open(&database)?, Queue::open(&database)?);
    let working = Queue::open(&database)?;

    let (receiver, sender) = (Arc::clone(telegram), Arc::clone(telegram));
    let shower = Arc::clone(telegram);
    thread::spawn(move || shower.show(&working));
    thread::spawn(move || receiver.receive(&incoming));
    thread::spawn(move || sender.deliver(&outgoing));
    Ok(())
}
