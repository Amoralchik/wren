//! Agent: her own loop. Build the prompt, call the model, run the tool
//! calls, repeat until done or over budget.

pub mod agent_loop;
pub mod model;
pub mod prompt;
mod redact;
pub mod tools;

use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_loop::{Budget, Look, Outcome, Progress, Purse, Setup};
use model::{Message, OpenAiCompatible};
use tools::{
    NOTE, PROPOSE_ACCESS, PROPOSE_CHANGE, PROPOSE_TRIGGER, SEARCH_JOURNAL, Tools, USE_SKILL,
    string_argument,
};

use crate::access::{self, Lasts};
use crate::jobs::queue::{Job, Kind, Queue};
use crate::jobs::worker;
use crate::memory;
use crate::opening;
use crate::settings;
use crate::skills;
use crate::suggestions::{self, Target};

const DEFAULT_API_BASE: &str = "https://openrouter.ai/api/v1";
/// The variables that hold Wren's own secrets. Commands never inherit them,
/// and their values are blanked out of tool results.
const SECRET_ENV: [&str; 3] = [
    "WREN_API_KEY",
    "WREN_TELEGRAM_TOKEN",
    crate::heartbeat::SETTING,
];
const LOGGED_RESULT_CHARS: usize = 2_000;
/// How much of each part of a job is looked back on.
const REFLECTED_CHARS: usize = 16_000;

/// Quick questions should fail quickly, but an hour of work should survive a
/// provider that is busy for a few minutes.
const ASK_WAITS: &[Duration] = &[Duration::from_secs(2), Duration::from_secs(8)];
const INVESTIGATE_WAITS: &[Duration] = &[
    Duration::from_secs(2),
    Duration::from_secs(8),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(300),
];

/// The model, the budgets and the data folder, read once from the settings.
pub struct Agent {
    model: OpenAiCompatible,
    ask: Budget,
    investigate: Budget,
    data_dir: PathBuf,
}

impl Agent {
    pub fn from_settings(data_dir: &Path) -> Result<Self, String> {
        let api_key = settings::required("WREN_API_KEY")?;
        let model_name = settings::required("WREN_MODEL")?;
        let api_base =
            settings::get("WREN_API_BASE").unwrap_or_else(|| DEFAULT_API_BASE.to_owned());

        Ok(Self {
            model: OpenAiCompatible::new(&api_base, api_key, model_name),
            ask: Budget {
                turns: settings::number("WREN_MAX_TURNS", 12)?,
                time: Duration::from_secs(settings::number("WREN_MAX_SECONDS", 120)?),
                cost_usd: settings::number("WREN_MAX_COST_USD", 0.25)?,
                retry_waits: ASK_WAITS,
            },
            investigate: Budget {
                turns: settings::number("WREN_INVESTIGATE_MAX_TURNS", 100)?,
                time: Duration::from_secs(settings::number("WREN_INVESTIGATE_MAX_SECONDS", 3600)?),
                cost_usd: settings::number("WREN_INVESTIGATE_MAX_COST_USD", 2.0)?,
                retry_waits: INVESTIGATE_WAITS,
            },
            data_dir: data_dir.to_owned(),
        })
    }

    /// Runs one job, from its saved progress if it has any. `question` is what
    /// the model gets to answer, `earlier` holds
    /// the questions and answers that came before it in the same chat, `now`
    /// the current time in words. `save` gets the progress after every step.
    /// `purse` holds the owner's money.
    pub fn run(
        &self,
        job: &Job,
        question: &str,
        earlier: &[(String, String)],
        now: &str,
        save: &dyn Fn(&Progress),
        purse: &Purse,
    ) -> Result<Outcome, String> {
        let log = |line: &str| worker::log(&self.data_dir, job.id, line);
        let tools = load_tools_for(&self.data_dir, job);
        let mut specs = Tools::specs();
        specs.push(Tools::journal_spec());
        let skills = skills::for_prompt(&self.data_dir);
        if !skills.is_empty() {
            specs.push(Tools::skill_spec());
        }
        let budget = match job.kind {
            Kind::Ask | Kind::Watch => &self.ask,
            Kind::Investigate | Kind::Review | Kind::Trigger => {
                specs.push(Tools::note_spec());
                if job.kind == Kind::Review {
                    specs.push(Tools::propose_spec());
                }
                &self.investigate
            }
        };

        if from_owner(job) {
            specs.push(Tools::trigger_spec());
            specs.push(Tools::access_spec());
        }

        let mut known = memory::for_prompt(&self.data_dir) + &skills;
        if from_owner(job) {
            known += &opening::for_prompt(&self.data_dir);
        }
        let system_prompt = prompt::system_prompt(job.kind, now, &known);
        let progress = match worker::load_progress(&self.data_dir, job.id) {
            Some(mut progress) => {
                log(&format!("going on after {} model call(s)", progress.turns));
                // The rest is as it was, but the time has moved on.
                if let Some(first) = progress.messages.first_mut() {
                    *first = Message::system(&system_prompt);
                }
                progress
            }
            None => Progress::new(&system_prompt, earlier, question),
        };

        let run_tool = |name: &str, arguments: &str| {
            // The owner sees these lines, and looking back sends them out.
            let shown = tools.presentable(arguments.to_owned());
            log(&format!("tool {name} {shown}"));
            let result = if name == PROPOSE_ACCESS && self.can_wait(job) {
                self.ask_owner(&tools, job, arguments)
                    .unwrap_or_else(|error| Some(format!("error: {error}")))?
            } else {
                self.call_tool(&tools, job, name, arguments)
            };
            log(&format!(
                "result {}",
                truncate(&result, LOGGED_RESULT_CHARS)
            ));
            Some(result)
        };
        agent_loop::run(
            &Setup {
                model: &self.model,
                tools: &specs,
                run_tool: &run_tool,
                save,
                budget,
                purse,
            },
            progress,
        )
    }
}

/// Reads what `propose_access` was called with, and the reason.
fn wanted_access(arguments: &str) -> Result<(Target, String), String> {
    // Some models send an empty text for what they leave out.
    let given = |key| {
        string_argument(arguments, key)
            .ok()
            .filter(|text| !text.trim().is_empty())
    };
    let target = match (given("command"), given("path")) {
        (Some(command), None) => Target::Command(command),
        (None, Some(path)) => Target::Path(path),
        _ => return Err("give either a command or a path".to_owned()),
    };
    Ok((target, string_argument(arguments, "why")?))
}

/// Only a job that the owner asked for. What a trigger, a watch or a review
/// reads must not lead to more triggers or more access.
fn from_owner(job: &Job) -> bool {
    matches!(job.kind, Kind::Ask | Kind::Investigate)
}

/// The tools under what the owner allows as of now: their two lists, and what
/// they approved.
pub fn load_tools(data_dir: &Path) -> Tools {
    let mut tools = Tools::load(
        data_dir,
        SECRET_ENV
            .iter()
            .filter_map(|name| settings::get(name))
            .collect(),
    );
    match Queue::open(&crate::database_path(data_dir)).and_then(|queue| access::allowed(&queue)) {
        Ok(allowed) => allowed
            .iter()
            .filter(|one| one.lasts == Lasts::Always)
            .for_each(|one| tools.allow(&one.target)),
        // Too little is allowed then, never too much.
        Err(error) => eprintln!("wren: could not look up what you allowed: {error}"),
    }
    tools
}

/// The same, with what the owner allowed for this job or its conversation.
fn load_tools_for(data_dir: &Path, job: &Job) -> Tools {
    let mut tools = load_tools(data_dir);
    // Nobody is there to ask for these when a watch or a trigger runs.
    if from_owner(job) {
        let found = Queue::open(&crate::database_path(data_dir))
            .and_then(|queue| access::allowed_for(&queue, job.id));
        match found {
            Ok(allowed) => allowed.iter().for_each(|one| {
                tools.allow_for_now(one.id, one.lasts == Lasts::Once, &one.target);
            }),
            Err(error) => eprintln!("wren: could not look up what you allowed: {error}"),
        }
    }
    tools
}

impl Agent {
    /// Read per job, so the owner's edits to the lists apply at once.
    fn tools(&self) -> Tools {
        load_tools(&self.data_dir)
    }

    /// Runs the tool calls of an earlier check again, under today's safe
    /// lists. Returns whether every one still returns the same. No calls
    /// prove nothing.
    pub fn still_the_same(&self, job: &Job, looks: &[Look]) -> bool {
        let tools = self.tools();
        !looks.is_empty()
            && looks.iter().all(|look| {
                look.returned(&self.call_tool(&tools, job, &look.tool, &look.arguments))
            })
    }

    /// Runs one tool call. Failures come back as text for the model to read,
    /// and no result leaves here without its secrets blanked out.
    fn call_tool(&self, tools: &Tools, job: &Job, name: &str, arguments: &str) -> String {
        let result = match name {
            NOTE if job.kind.is_long() => string_argument(arguments, "text")
                .and_then(|text| worker::note(&self.data_dir, job.id, &text))
                .map(|()| "noted".to_owned()),
            PROPOSE_CHANGE if job.kind == Kind::Review => self
                .propose_change(arguments)
                .map(|()| "sent to the owner, who decides".to_owned()),
            PROPOSE_ACCESS if from_owner(job) => self
                .propose_access(tools, arguments)
                .map(|()| "sent to the owner, who decides. It is not allowed yet".to_owned()),
            PROPOSE_TRIGGER if from_owner(job) => self
                .propose_trigger(tools, arguments)
                .map(|()| "sent to the owner, who decides. It is not on yet".to_owned()),
            USE_SKILL => string_argument(arguments, "name").and_then(|skill| {
                skills::load(&self.data_dir, skill.trim())
                    .ok_or_else(|| format!("there is no skill '{skill}'"))
            }),
            SEARCH_JOURNAL => string_argument(arguments, "words")
                .map(|words| memory::search_journal(&self.data_dir, &words)),
            _ => self.use_up(tools, job, name, arguments).and_then(|()| {
                tools.run(name, arguments).map_err(|error| {
                    match access::way_to_allow(&self.data_dir, tools, name, arguments) {
                        Some(way) if way.contains("\n/allow ") && self.can_wait(job) => format!(
                            "{error}. If you need it, ask for it with `{PROPOSE_ACCESS}` now, \
                             before you answer. {way}"
                        ),
                        Some(way) => format!("{error}. {way}"),
                        None => error,
                    }
                })
            }),
        };
        tools.presentable(result.unwrap_or_else(|error| format!("error: {error}")))
    }

    /// Notes that this job uses a one-time permission, before it does.
    fn use_up(&self, tools: &Tools, job: &Job, name: &str, arguments: &str) -> Result<(), String> {
        let Some(id) = tools.uses_up(name, arguments) else {
            return Ok(());
        };
        let queue = Queue::open(&crate::database_path(&self.data_dir))?;
        if access::use_once(&queue, id, job.id)? {
            Ok(())
        } else {
            Err("this was allowed once, and that is used up".to_owned())
        }
    }

    fn propose_change(&self, arguments: &str) -> Result<(), String> {
        let path = string_argument(arguments, "path")?;
        let new = string_argument(arguments, "new_text")?;
        let why = string_argument(arguments, "why")?;
        // Some models send an empty text for what they leave out.
        let old = string_argument(arguments, "old_text")
            .ok()
            .filter(|old| !old.is_empty());
        let queue = Queue::open(&crate::database_path(&self.data_dir))?;
        suggestions::suggest_change(&queue, &self.data_dir, &path, old.as_deref(), &new, &why)
    }

    /// Whether the owner sees what this job asks, and can answer it. `wren ask`
    /// stands alone: nobody may be there to press a button.
    fn can_wait(&self, job: &Job) -> bool {
        from_owner(job)
            && Queue::open(&crate::database_path(&self.data_dir))
                .and_then(|queue| queue.chat_of(job.id))
                .is_ok_and(|chat| chat.is_some())
    }

    /// Asks for a permission, and returns the owner's answer. `None` while
    /// there is none: the job is set aside, and calls this again.
    fn ask_owner(
        &self,
        tools: &Tools,
        job: &Job,
        arguments: &str,
    ) -> Result<Option<String>, String> {
        let queue = Queue::open(&crate::database_path(&self.data_dir))?;
        if queue.waits_for(job.id)?.is_some() {
            let answer = access::answer(&queue, job.id)?;
            if answer.is_some() {
                queue.wait_for(job.id, None)?;
            }
            return Ok(answer);
        }
        let (target, why) = wanted_access(arguments)?;
        let asked = suggestions::ask_access(&queue, &self.data_dir, tools, &target, &why, job.id)?;
        let Some(id) = asked else {
            return Ok(Some(access::REFUSED.to_owned()));
        };
        queue.wait_for(job.id, Some(id))?;
        Ok(None)
    }

    fn propose_access(&self, tools: &Tools, arguments: &str) -> Result<(), String> {
        let (target, why) = wanted_access(arguments)?;
        let queue = Queue::open(&crate::database_path(&self.data_dir))?;
        suggestions::suggest_access(&queue, &self.data_dir, tools, &target, &why)
    }

    fn propose_trigger(&self, tools: &Tools, arguments: &str) -> Result<(), String> {
        let command = string_argument(arguments, "command")?;
        let task = string_argument(arguments, "task")?;
        let why = string_argument(arguments, "why")?;
        let queue = Queue::open(&crate::database_path(&self.data_dir))?;
        let check = |command: &str| {
            tools.check(command).map_err(|error| {
                format!("{error}. If it is not allowed, suggest it with `{PROPOSE_ACCESS}` first")
            })
        };
        suggestions::suggest_trigger(&queue, &check, &command, &task, &why)
    }

    /// Looks back on a finished job, and returns what the model wants to
    /// change in memory. `not_accepted` holds earlier suggestions to leave be.
    pub fn reflect(
        &self,
        job: &Job,
        earlier: &[(String, String)],
        not_accepted: &str,
        purse: &Purse,
    ) -> Result<Outcome, String> {
        let mut parts = Vec::new();
        let mut part = |title: &str, content: &str| {
            let content = match content.trim() {
                "" => "(empty)".to_owned(),
                content => truncate(content, REFLECTED_CHARS),
            };
            parts.push(format!("## {title}\n{content}"));
        };
        for file in memory::File::ALL {
            part(file.name(), &file.load(&self.data_dir));
        }
        part("skills", &skills::overview(&self.data_dir));
        part("Suggested before, do not repeat", not_accepted);
        for (asked, answered) in earlier.iter().rev().take(2).rev() {
            part("Earlier in the chat, the owner", asked);
            part("Earlier in the chat, Wren", answered);
        }
        part("The job, from the owner", &job.question());
        if job.kind.is_long() {
            part("Wren's notes", &worker::load_notes(&self.data_dir, job.id));
        }
        let calls = worker::tool_calls(&self.data_dir, job.id);
        part("What Wren ran", &calls.join("\n"));
        for skill in skills::list(&self.data_dir) {
            // Loaded by this job, so it may need a correction.
            let loaded = |call: &String| {
                call.starts_with(USE_SKILL) && call.contains(&format!("\"{}\"", skill.name))
            };
            if calls.iter().any(loaded) {
                let text = skills::load(&self.data_dir, &skill.name).unwrap_or_default();
                let text = self.tools().presentable(text);
                part(&format!("The skill {} that Wren used", skill.name), &text);
            }
        }
        part("Wren's answer", job.answer.as_deref().unwrap_or_default());

        agent_loop::run(
            &Setup {
                model: &self.model,
                tools: &[],
                run_tool: &|_, _| Some("error: there are no tools here".to_owned()),
                save: &|_| {},
                budget: &self.ask,
                purse,
            },
            Progress::new(prompt::REFLECT, &[], &parts.join("\n\n")),
        )
    }
}

/// Cuts `text` to at most `max` characters and says so when it did.
pub fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}\n[truncated to {max} characters]")
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use super::model::OpenAiCompatible;
    use super::tools::{PROPOSE_ACCESS, PROPOSE_TRIGGER, SEARCH_JOURNAL, Tools, USE_SKILL};
    use super::{Agent, Budget};
    use crate::jobs::queue::Kind;
    use crate::jobs::queue::tests::memory_queue;
    use crate::skills;

    fn agent(data_dir: &Path) -> Agent {
        let budget = || Budget {
            turns: 1,
            time: Duration::ZERO,
            cost_usd: 1.0,
            retry_waits: &[],
        };
        Agent {
            model: OpenAiCompatible::new("http://127.0.0.1:9", String::new(), String::new()),
            ask: budget(),
            investigate: budget(),
            data_dir: data_dir.to_owned(),
        }
    }

    #[test]
    fn only_the_owners_own_jobs_can_suggest_a_trigger_or_more_access() {
        let dir = std::env::temp_dir().join(format!("wren-propose-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let arguments = r#"{"command":"git ls-remote","task":"tell me","why":"news"}"#;
        let queue = memory_queue();
        for (kind, expected) in [
            (Kind::Trigger, "unknown tool"),
            (Kind::Watch, "unknown tool"),
            (Kind::Review, "unknown tool"),
            // Allowed to ask, but the command is not on the list.
            (Kind::Ask, "suggest it with `propose_access`"),
            (Kind::Investigate, "suggest it with `propose_access`"),
        ] {
            let id = queue.enqueue("x", kind).expect("enqueue");
            let job = queue.get(id).expect("get").expect("the job");
            let tools = Tools::load(&dir, Vec::new());
            let said = agent(&dir).call_tool(&tools, &job, PROPOSE_TRIGGER, arguments);
            assert!(said.contains(expected), "{kind:?}: {said}");
            let said = agent(&dir).call_tool(&tools, &job, PROPOSE_ACCESS, "{}");
            let offered = !said.contains("unknown tool");
            assert_eq!(offered, matches!(kind, Kind::Ask | Kind::Investigate));
        }
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    /// The owner may have written these by hand, with a password in them.
    #[test]
    fn skills_and_the_journal_come_without_secrets() {
        let dir = std::env::temp_dir().join(format!("wren-own-tools-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let skill = skills::path(&dir, "check-site");
        let journal = dir.join("memory").join("journal").join("2026-12.md");
        for (path, text) in [
            (
                &skill,
                "When: asked\nDB_PASSWORD=hunter2\nkey: s3cret-key\n",
            ),
            (&journal, "- 2026-12-24 job 1: site? -> token: hunter2\n"),
        ] {
            std::fs::create_dir_all(path.parent().expect("a folder")).expect("create");
            std::fs::write(path, text).expect("write");
        }
        let queue = memory_queue();
        let id = queue.enqueue("site?", Kind::Ask).expect("enqueue");
        let job = queue.get(id).expect("get").expect("the job");
        let tools = Tools::load(&dir, vec!["s3cret-key".to_owned()]);
        let call = |name, arguments| agent(&dir).call_tool(&tools, &job, name, arguments);
        let skill = call(USE_SKILL, r#"{"name":"check-site"}"#);
        let journal = call(SEARCH_JOURNAL, r#"{"words":"site"}"#);
        std::fs::remove_dir_all(&dir).expect("clean up");
        assert!(skill.contains("When: asked"), "{skill}");
        assert!(journal.contains("job 1: site?"), "{journal}");
        for text in [skill, journal] {
            assert!(text.contains("[redacted]"), "{text}");
            assert!(
                !text.contains("hunter2") && !text.contains("s3cret"),
                "{text}"
            );
        }
    }
}
