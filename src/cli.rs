//! Command line entry point.
//!
//! Knows every command in `USAGE`.

use std::process::ExitCode;
use std::thread;
use std::time::Duration;

use crate::access::Lasts;
use crate::jobs::queue::{DONE, FAILED, Job, Kind, Queue};
use crate::jobs::worker;
use crate::{
    access, backup, daemon, memory, notices, opening, review, skills, spending, suggestions,
    triggers, ui, update, watches,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const POLL_WAIT: Duration = Duration::from_millis(500);
const LISTED_JOBS: u32 = 20;

const JOB_USAGE: &str = "use 'job list', 'job show <id>' or 'job retry <id>'";

const MEMORY_USAGE: &str =
    "use 'memory show', 'memory approve <id> [once]', 'memory reject <id>' or 'memory history'";

const SKILL_USAGE: &str = "use 'skill list', 'skill show <name>' or 'skill remove <name>'";

const WATCH_USAGE: &str = "use 'watch add <when> <what>', 'watch list' or 'watch remove <id>'";

const TRIGGER_USAGE: &str = "use 'trigger list' or 'trigger remove <id>'";

const ALLOWED_USAGE: &str = "use 'allowed list' or 'allowed remove <id>'";

const USAGE: &str = "\
Usage: wren <COMMAND>

Commands:
  ui                  Set her up and chat with her, in the terminal
  ask <question>      Queue a question and wait for the daemon's answer
  investigate <task>  Queue a long task that ends in a report, and return
  review [focus]      Look for things to improve on the server. Also runs weekly
  watch add <when> <what>  Check something on a schedule, and tell you when it changes.
                      When: 'every 30m', 'every 2h', 'daily 08:00', or cron in quotes
  watch list          Show what is being watched
  watch remove <id>   Stop watching it
  trigger list        Show what she does by herself when something happens.
                      To set one up, ask her for it
  trigger remove <id> Stop doing it
  allow run <command>, allow read <folder>
                      Let her use it. Then approve it with 'memory approve'
  allowed list        Show the commands and folders you allowed on top of the safe lists
  allowed remove <id> Take that back
  memory show         Show what she remembers, and what she suggests to remember
  memory approve <id> [once], memory reject <id>
                      Judge a suggestion, of any kind
  memory history      Show what you approved and rejected, and when
  skill list          Show the tasks she has saved steps for
  skill show <name>, skill remove <name>
                      Show or remove one
  job list            Show the latest jobs
  job show <id>       Show one job in full
  job retry <id>      Let a failed job go on where it stopped
  spending            Show what the model calls cost, and the limits
  backup              Make a backup now. She also makes one every day
  restore [name]      List the backups, or go back to one. Stop her first
  update              Get the newest version and restart her, on the server
  daemon              Run the worker that does the jobs, and the Telegram bot

Options:
  -V, --version   Print the version
  -h, --help      Print this help

Settings (environment variables, or lines in <data>/wren.env, which `wren ui` writes):
  WREN_DATA_DIR      Folder for wren.db, the safe lists and job logs [default: data]
  WREN_API_KEY       Key for the model API (daemon)
  WREN_MODEL         Model name, as the provider spells it (daemon)
  WREN_API_BASE      OpenAI-compatible base URL [default: https://openrouter.ai/api/v1]
  WREN_MAX_TURNS     Model calls allowed per job [default: 12]
  WREN_MAX_SECONDS   Seconds allowed per job [default: 120]
  WREN_MAX_COST_USD  Dollars allowed per job [default: 0.25]
  WREN_INVESTIGATE_MAX_TURNS, _MAX_SECONDS, _MAX_COST_USD
                     The same limits for an investigation [default: 100, 3600, 2.00]
  WREN_DAILY_LIMIT_USD, WREN_MONTHLY_LIMIT_USD
                     Dollars allowed for all jobs together [default: 5.00, 30.00]
  WREN_REVIEW        When to review the server, as cron, or 'off' [default: 0 9 * * 1]
  WREN_HEARTBEAT_URL Address to open every 5 minutes while all is well [default: none]
  WREN_TELEGRAM_TOKEN     Bot token from @BotFather (daemon; leave both out for no bot)
  WREN_TELEGRAM_OWNER_ID  Your numeric Telegram user ID, the only one she answers";

/// What the arguments ask for.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    Ui,
    Ask(String),
    Investigate(String),
    Review(String),
    SkillList,
    SkillShow(String),
    SkillRemove(String),
    MemoryShow,
    MemoryHistory,
    MemoryJudge(i64, Option<Lasts>),
    WatchAdd(String),
    WatchList,
    WatchRemove(i64),
    TriggerList,
    TriggerRemove(i64),
    Allow(String),
    AllowedList,
    AllowedRemove(i64),
    JobList,
    JobShow(i64),
    JobRetry(i64),
    Spending,
    Backup,
    Restore(Option<String>),
    /// Whether the owner asked for it in the chat.
    Update(bool),
    /// Not in the help: an update reports with it.
    Tell(String),
    /// Not in the help either: the service that opens folders runs the first
    /// as root, which runs the others as her user.
    OpenApproved,
    ToOpen,
    Opened(String, i64, String),
    /// Whether it ends together with the window that started it.
    Daemon(bool),
    Version,
    Help,
    Invalid(String),
}

fn parse(mut args: impl Iterator<Item = String>) -> Command {
    match args.next().as_deref() {
        Some("ui") => Command::Ui,
        Some(command @ ("ask" | "investigate")) => {
            let request = args.collect::<Vec<_>>().join(" ");
            match (command, request.trim().is_empty()) {
                ("ask", false) => Command::Ask(request),
                ("ask", true) => Command::Invalid("ask needs a question".to_owned()),
                (_, false) => Command::Investigate(request),
                (_, true) => Command::Invalid("investigate needs a task".to_owned()),
            }
        }
        Some("review") => {
            let focus = args.collect::<Vec<_>>().join(" ");
            Command::Review(if focus.trim().is_empty() {
                review::REQUEST.to_owned()
            } else {
                focus
            })
        }
        Some("watch") => parse_watch(args),
        Some("trigger") => match (args.next().as_deref(), args.next().map(|id| id.parse())) {
            (Some("list"), None) => Command::TriggerList,
            (Some("remove"), Some(Ok(id))) => Command::TriggerRemove(id),
            _ => Command::Invalid(TRIGGER_USAGE.to_owned()),
        },
        Some("allow") => Command::Allow(args.collect::<Vec<_>>().join(" ")),
        Some("allowed") => match (args.next().as_deref(), args.next().map(|id| id.parse())) {
            (Some("list"), None) => Command::AllowedList,
            (Some("remove"), Some(Ok(id))) => Command::AllowedRemove(id),
            _ => Command::Invalid(ALLOWED_USAGE.to_owned()),
        },
        Some("memory") => match (args.next().as_deref(), args.next().map(|id| id.parse())) {
            (Some("show"), None) => Command::MemoryShow,
            (Some("history"), None) => Command::MemoryHistory,
            (Some("approve"), Some(Ok(id))) => match args.next().as_deref() {
                None => Command::MemoryJudge(id, Some(Lasts::Always)),
                Some("once") => Command::MemoryJudge(id, Some(Lasts::Once)),
                _ => Command::Invalid(MEMORY_USAGE.to_owned()),
            },
            (Some("reject"), Some(Ok(id))) => Command::MemoryJudge(id, None),
            _ => Command::Invalid(MEMORY_USAGE.to_owned()),
        },
        Some("skill") => match (args.next().as_deref(), args.next()) {
            (Some("list"), None) => Command::SkillList,
            (Some("show"), Some(name)) => Command::SkillShow(name),
            (Some("remove"), Some(name)) => Command::SkillRemove(name),
            _ => Command::Invalid(SKILL_USAGE.to_owned()),
        },
        Some("job") => match (args.next().as_deref(), args.next()) {
            (Some("list"), None) => Command::JobList,
            (Some(action @ ("show" | "retry")), Some(id)) => match id.parse() {
                Ok(id) if action == "show" => Command::JobShow(id),
                Ok(id) => Command::JobRetry(id),
                Err(_) => Command::Invalid(format!("'{id}' is not a job id")),
            },
            _ => Command::Invalid(JOB_USAGE.to_owned()),
        },
        Some("spending") => Command::Spending,
        Some("backup") => Command::Backup,
        Some("restore") => Command::Restore(args.next()),
        Some("update" | "--update") => {
            Command::Update(args.next().as_deref() == Some(update::FROM_CHAT))
        }
        Some("tell") => Command::Tell(args.collect::<Vec<_>>().join(" ")),
        Some("open-approved") => Command::OpenApproved,
        Some("to-open") => Command::ToOpen,
        Some("opened") => match (args.next(), args.next().map(|id| id.parse()), args.next()) {
            (Some(what), Some(Ok(id)), Some(error)) => Command::Opened(what, id, error),
            _ => Command::Invalid("only the service wren-open uses this".to_owned()),
        },
        Some("daemon") => {
            Command::Daemon(args.next().as_deref() == Some(daemon::UNTIL_STDIN_CLOSES))
        }
        Some("--version" | "-V") => Command::Version,
        Some("--help" | "-h") | None => Command::Help,
        Some(other) => Command::Invalid(format!("unknown argument '{other}'")),
    }
}

fn parse_watch(mut args: impl Iterator<Item = String>) -> Command {
    let action = args.next();
    let rest = args.collect::<Vec<_>>().join(" ");
    match (action.as_deref(), rest.parse()) {
        (Some("add"), _) => Command::WatchAdd(rest),
        (Some("list"), _) if rest.is_empty() => Command::WatchList,
        (Some("remove"), Ok(id)) => Command::WatchRemove(id),
        _ => Command::Invalid(WATCH_USAGE.to_owned()),
    }
}

/// Runs the CLI with the arguments that follow the program name.
pub fn run(args: impl Iterator<Item = String>) -> ExitCode {
    let result = match parse(args) {
        Command::Ui => ui::run(&crate::data_dir()).map(|()| ExitCode::SUCCESS),
        Command::Ask(question) => ask(&question),
        Command::Investigate(task) => start(&task, Kind::Investigate),
        Command::Review(focus) => start(&focus, Kind::Review),
        Command::SkillList => {
            println!("{}", skills::overview(&crate::data_dir()));
            Ok(ExitCode::SUCCESS)
        }
        Command::SkillShow(name) => skill_show(&name),
        Command::SkillRemove(name) => skill_remove(&name),
        Command::MemoryShow => memory_show(),
        Command::MemoryHistory => memory_history(),
        Command::MemoryJudge(id, word) => memory_judge(id, word),
        Command::WatchAdd(text) => watch_add(&text),
        Command::WatchList => watch_list(),
        Command::WatchRemove(id) => watch_remove(id),
        Command::TriggerList => trigger_list(),
        Command::TriggerRemove(id) => trigger_remove(id),
        Command::Allow(what) => allow(&what),
        Command::AllowedList => allowed_list(),
        Command::AllowedRemove(id) => allowed_remove(id),
        Command::JobList => job_list(),
        Command::JobShow(id) => job_show(id),
        Command::JobRetry(id) => job_retry(id),
        Command::Spending => show_spending(),
        Command::Backup => make_backup(),
        Command::Restore(name) => restore(name.as_deref()),
        Command::Update(from_chat) => if from_chat {
            update::run_from_chat()
        } else {
            update::run()
        }
        .map(|news| {
            println!("{news}");
            ExitCode::SUCCESS
        }),
        Command::Tell(text) => open_queue()
            .and_then(|queue| notices::tell(&queue, &text))
            .map(|()| ExitCode::SUCCESS),
        Command::OpenApproved => opening::run_as_root().map(|()| ExitCode::SUCCESS),
        Command::ToOpen => open_queue()
            .and_then(|queue| opening::pending(&queue))
            .map(|list| {
                print!("{list}");
                ExitCode::SUCCESS
            }),
        Command::Opened(what, id, error) => open_queue()
            .and_then(|queue| opening::settle(&queue, &what, id, &error))
            .map(|()| ExitCode::SUCCESS),
        Command::Daemon(with_window) => {
            if with_window {
                daemon::stop_with_window();
            }
            daemon::run(&crate::data_dir()).map(|never| match never {})
        }
        Command::Version => {
            println!("wren {VERSION}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Help => {
            println!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        Command::Invalid(problem) => {
            eprintln!("wren: {problem}\n\n{USAGE}");
            Ok(ExitCode::from(2))
        }
    };
    result.unwrap_or_else(|error| {
        eprintln!("wren: {error}");
        ExitCode::FAILURE
    })
}

fn open_queue() -> Result<Queue, String> {
    Queue::open(&crate::database_path(&crate::data_dir()))
}

/// Queues the question, then waits for the daemon to finish it.
fn ask(question: &str) -> Result<ExitCode, String> {
    let queue = open_queue()?;
    let id = queue.enqueue(question, Kind::Ask)?;
    eprintln!(
        "job {id} queued; waiting for the daemon (Ctrl+C stops waiting, the job stays queued)"
    );

    loop {
        let job = queue
            .get(id)?
            .ok_or_else(|| format!("job {id} disappeared from the queue"))?;
        match job.status.as_str() {
            DONE => {
                if let Some(answer) = job.answer.as_deref().filter(|a| !a.is_empty()) {
                    println!("{answer}");
                }
                eprintln!(
                    "[job {id}, turns: {}, cost: ${:.4}]",
                    job.turns.unwrap_or(0),
                    job.cost_usd.unwrap_or(0.0)
                );
                return Ok(match job.note {
                    Some(reason) => {
                        eprintln!("wren: stopped early: {reason}");
                        ExitCode::FAILURE
                    }
                    None => ExitCode::SUCCESS,
                });
            }
            FAILED => {
                return Err(format!(
                    "job {id} failed: {}",
                    job.note.as_deref().unwrap_or("no reason recorded")
                ));
            }
            _ => thread::sleep(POLL_WAIT),
        }
    }
}

/// Queues the task and returns at once: it may take an hour.
fn start(task: &str, kind: Kind) -> Result<ExitCode, String> {
    let id = open_queue()?.enqueue(task, kind)?;
    println!("job {id} queued; follow it with 'wren job show {id}'");
    Ok(ExitCode::SUCCESS)
}

fn memory_show() -> Result<ExitCode, String> {
    println!("{}", memory::overview(&crate::data_dir()));
    let waiting = suggestions::overview(&open_queue()?)?;
    if !waiting.is_empty() {
        println!("\n{waiting}");
    }
    Ok(ExitCode::SUCCESS)
}

fn memory_judge(id: i64, word: Option<Lasts>) -> Result<ExitCode, String> {
    println!(
        "{}",
        suggestions::judge_for(&open_queue()?, &crate::data_dir(), id, word)?
    );
    Ok(ExitCode::SUCCESS)
}

fn skill_show(name: &str) -> Result<ExitCode, String> {
    let text = skills::load(&crate::data_dir(), name)
        .ok_or_else(|| format!("there is no skill '{name}'"))?;
    print!("{text}");
    Ok(ExitCode::SUCCESS)
}

fn skill_remove(name: &str) -> Result<ExitCode, String> {
    if !suggestions::remove_skill(&crate::data_dir(), name)? {
        return Err(format!("there is no skill '{name}'"));
    }
    println!("skill '{name}' removed");
    Ok(ExitCode::SUCCESS)
}

fn watch_add(text: &str) -> Result<ExitCode, String> {
    println!("{}", watches::add(&open_queue()?, text)?);
    Ok(ExitCode::SUCCESS)
}

fn watch_list() -> Result<ExitCode, String> {
    println!("{}", watches::overview(&open_queue()?)?);
    Ok(ExitCode::SUCCESS)
}

fn watch_remove(id: i64) -> Result<ExitCode, String> {
    if !watches::remove(&open_queue()?, id)? {
        return Err(format!("there is no watch {id}"));
    }
    println!("watch {id} removed");
    Ok(ExitCode::SUCCESS)
}

fn trigger_list() -> Result<ExitCode, String> {
    println!("{}", triggers::overview(&open_queue()?)?);
    Ok(ExitCode::SUCCESS)
}

fn trigger_remove(id: i64) -> Result<ExitCode, String> {
    if !triggers::remove(&open_queue()?, id)? {
        return Err(format!("there is no trigger {id}"));
    }
    println!("trigger {id} removed");
    Ok(ExitCode::SUCCESS)
}

fn allow(what: &str) -> Result<ExitCode, String> {
    let queue = open_queue()?;
    println!("{}", access::ask(&queue, &crate::data_dir(), what)?);
    let waiting = suggestions::overview(&queue)?;
    if !waiting.is_empty() {
        println!("\n{waiting}\n\nUse 'memory approve <id>' or 'memory approve <id> once'.");
    }
    Ok(ExitCode::SUCCESS)
}

fn allowed_list() -> Result<ExitCode, String> {
    println!("{}", access::overview(&open_queue()?)?);
    Ok(ExitCode::SUCCESS)
}

fn allowed_remove(id: i64) -> Result<ExitCode, String> {
    if !access::remove(&open_queue()?, &crate::data_dir(), id)? {
        return Err(format!("there is no permission {id}"));
    }
    println!("{id} is no longer allowed");
    Ok(ExitCode::SUCCESS)
}

fn job_retry(id: i64) -> Result<ExitCode, String> {
    if !open_queue()?.retry(id)? {
        return Err(format!("there is no failed job {id}"));
    }
    println!("job {id} queued again");
    Ok(ExitCode::SUCCESS)
}

fn memory_history() -> Result<ExitCode, String> {
    println!("{}", suggestions::history(&open_queue()?)?);
    Ok(ExitCode::SUCCESS)
}

fn make_backup() -> Result<ExitCode, String> {
    let name = backup::make(&open_queue()?, &crate::data_dir())?;
    println!("backup {name} made");
    Ok(ExitCode::SUCCESS)
}

fn restore(name: Option<&str>) -> Result<ExitCode, String> {
    let data_dir = crate::data_dir();
    if let Some(name) = name {
        println!("{}", backup::restore(&data_dir, name)?);
        return Ok(ExitCode::SUCCESS);
    }
    let names = backup::list(&data_dir);
    if names.is_empty() {
        println!("no backups yet");
    } else {
        println!(
            "{}\n\nGo back to one with 'wren restore <name>'.",
            names.join("\n")
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn show_spending() -> Result<ExitCode, String> {
    let limits = spending::Limits::from_settings()?;
    println!("{}", spending::overview(&open_queue()?, limits)?);
    Ok(ExitCode::SUCCESS)
}

fn job_list() -> Result<ExitCode, String> {
    let jobs = open_queue()?.list(LISTED_JOBS)?;
    if jobs.is_empty() {
        println!("no jobs yet");
    }
    for job in jobs {
        println!("{}", list_line(&job));
    }
    Ok(ExitCode::SUCCESS)
}

fn list_line(job: &Job) -> String {
    format!(
        "{:>5}  {:<8} {}  {}",
        job.id,
        job.status,
        job.created_at,
        job.short_request()
    )
}

fn job_show(id: i64) -> Result<ExitCode, String> {
    let job = open_queue()?
        .get(id)?
        .ok_or_else(|| format!("there is no job {id}"))?;

    println!("job:      {}", job.id);
    println!("status:   {}", job.status);
    println!("request:  {}", job.request);
    println!("created:  {} UTC", job.created_at);
    if let Some(started) = &job.started_at {
        println!("started:  {started} UTC (attempt {})", job.attempts);
    }
    if let Some(finished) = &job.finished_at {
        println!("finished: {finished} UTC");
    }
    if let (Some(turns), Some(cost)) = (job.turns, job.cost_usd) {
        println!("used:     {turns} turn(s), ${cost:.4}");
    }
    if let Some(note) = &job.note {
        println!("note:     {note}");
    }
    println!(
        "log:      {}",
        worker::log_path(&crate::data_dir(), job.id).display()
    );
    let report = worker::report_path(&crate::data_dir(), job.id);
    if report.exists() {
        println!("report:   {}", report.display());
    }
    if let Some(answer) = &job.answer {
        println!("\n{answer}");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::{
        ALLOWED_USAGE, Command, JOB_USAGE, Lasts, MEMORY_USAGE, SKILL_USAGE, TRIGGER_USAGE,
        WATCH_USAGE, parse,
    };

    fn parse_strs(args: &[&str]) -> Command {
        parse(args.iter().map(|arg| (*arg).to_owned()))
    }

    fn invalid(problem: &str) -> Command {
        Command::Invalid(problem.to_owned())
    }

    #[test]
    fn version_flags() {
        assert_eq!(parse_strs(&["--version"]), Command::Version);
        assert_eq!(parse_strs(&["-V"]), Command::Version);
    }

    #[test]
    fn no_arguments_shows_help() {
        assert_eq!(parse_strs(&[]), Command::Help);
        assert_eq!(parse_strs(&["--help"]), Command::Help);
    }

    #[test]
    fn unknown_argument_is_reported() {
        assert_eq!(parse_strs(&["dance"]), invalid("unknown argument 'dance'"));
    }

    #[test]
    fn ask_joins_its_words_into_one_question() {
        assert_eq!(
            parse_strs(&["ask", "how", "full", "is", "the", "disk?"]),
            Command::Ask("how full is the disk?".to_owned())
        );
        assert_eq!(
            parse_strs(&["ask", "how full is the disk?"]),
            Command::Ask("how full is the disk?".to_owned())
        );
    }

    #[test]
    fn investigate_takes_a_task() {
        assert_eq!(
            parse_strs(&["investigate", "slow", "builds"]),
            Command::Investigate("slow builds".to_owned())
        );
        assert_eq!(
            parse_strs(&["review"]),
            Command::Review(crate::review::REQUEST.to_owned())
        );
        assert_eq!(
            parse_strs(&["review", "nginx"]),
            Command::Review("nginx".to_owned())
        );
        assert_eq!(
            parse_strs(&["investigate"]),
            invalid("investigate needs a task")
        );
    }

    #[test]
    fn memory_commands() {
        assert_eq!(parse_strs(&["memory", "show"]), Command::MemoryShow);
        assert_eq!(
            parse_strs(&["memory", "approve", "3"]),
            Command::MemoryJudge(3, Some(Lasts::Always))
        );
        assert_eq!(
            parse_strs(&["memory", "reject", "3"]),
            Command::MemoryJudge(3, None)
        );
        for wrong in [
            &["memory"][..],
            &["memory", "approve"],
            &["memory", "show", "3"],
        ] {
            assert_eq!(parse_strs(wrong), invalid(MEMORY_USAGE));
        }
    }

    #[test]
    fn skill_commands() {
        assert_eq!(parse_strs(&["skill", "list"]), Command::SkillList);
        assert_eq!(
            parse_strs(&["skill", "show", "check-disk"]),
            Command::SkillShow("check-disk".to_owned())
        );
        assert_eq!(
            parse_strs(&["skill", "remove", "check-disk"]),
            Command::SkillRemove("check-disk".to_owned())
        );
        assert_eq!(parse_strs(&["skill", "show"]), invalid(SKILL_USAGE));
    }

    #[test]
    fn watch_commands() {
        assert_eq!(
            parse_strs(&["watch", "add", "0 9 * * 1", "updates?"]),
            Command::WatchAdd("0 9 * * 1 updates?".to_owned())
        );
        assert_eq!(parse_strs(&["watch", "list"]), Command::WatchList);
        assert_eq!(
            parse_strs(&["watch", "remove", "3"]),
            Command::WatchRemove(3)
        );
        assert_eq!(parse_strs(&["watch", "remove"]), invalid(WATCH_USAGE));
    }

    #[test]
    fn trigger_commands() {
        assert_eq!(parse_strs(&["trigger", "list"]), Command::TriggerList);
        assert_eq!(
            parse_strs(&["trigger", "remove", "3"]),
            Command::TriggerRemove(3)
        );
        assert_eq!(parse_strs(&["trigger", "remove"]), invalid(TRIGGER_USAGE));
    }

    #[test]
    fn allowed_commands() {
        assert_eq!(parse_strs(&["allowed", "list"]), Command::AllowedList);
        assert_eq!(
            parse_strs(&["allowed", "remove", "3"]),
            Command::AllowedRemove(3)
        );
        assert_eq!(parse_strs(&["allowed", "add"]), invalid(ALLOWED_USAGE));
    }

    #[test]
    fn ask_without_a_question_is_invalid() {
        assert_eq!(parse_strs(&["ask"]), invalid("ask needs a question"));
    }

    #[test]
    fn job_commands() {
        assert_eq!(parse_strs(&["job", "list"]), Command::JobList);
        assert_eq!(parse_strs(&["job", "show", "12"]), Command::JobShow(12));
        assert_eq!(parse_strs(&["job", "retry", "12"]), Command::JobRetry(12));
        assert_eq!(
            parse_strs(&["job", "show", "twelve"]),
            invalid("'twelve' is not a job id")
        );
        assert_eq!(parse_strs(&["job"]), invalid(JOB_USAGE));
        assert_eq!(parse_strs(&["job", "show"]), invalid(JOB_USAGE));
    }

    #[test]
    fn ui_command() {
        assert_eq!(parse_strs(&["ui"]), Command::Ui);
    }

    #[test]
    fn update_command() {
        assert_eq!(parse_strs(&["update"]), Command::Update(false));
        assert_eq!(parse_strs(&["--update"]), Command::Update(false));
        assert_eq!(
            parse_strs(&["update", crate::update::FROM_CHAT]),
            Command::Update(true)
        );
    }

    #[test]
    fn daemon_command() {
        assert_eq!(parse_strs(&["daemon"]), Command::Daemon(false));
        assert_eq!(
            parse_strs(&["daemon", crate::daemon::UNTIL_STDIN_CLOSES]),
            Command::Daemon(true)
        );
    }
}
