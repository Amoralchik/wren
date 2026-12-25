//! The Telegram bot chat.
//!
//! Two loops, each on its own thread: `receive` long-polls for messages and
//! queues them, `deliver` sends finished jobs back. What still has to be sent
//! lives in the job table, so a restart or an outage loses nothing.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::agent::truncate;
use crate::jobs::queue::{FAILED, Job, Kind, Queue, RUNNING, after_command};
use crate::memory;
use crate::notices;
use crate::settings;
use crate::skills;
use crate::spending::{self, Limits};
use crate::suggestions;
use crate::update;
use crate::watches;

const DEFAULT_API_BASE: &str = "https://api.telegram.org";
/// How long Telegram holds a poll open while there is nothing new.
const POLL_SECONDS: u64 = 50;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(POLL_SECONDS + 15);
const DELIVER_WAIT: Duration = Duration::from_secs(1);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(60);
/// Without contact for this long, the chat counts as down. A quiet poll takes
/// almost a minute, and a short outage is no news.
const CONTACT: Duration = Duration::from_mins(5);
/// Telegram's limit for one message, in UTF-16 units.
const MAX_MESSAGE_UNITS: usize = 4096;
/// Leaves room for characters that count double.
const MAX_LONG_CHARS: usize = 3500;
const MAX_NOTE_CHARS: usize = 500;
const STATUS_JOBS: u32 = 5;
const APPROVE: &str = "yes";
const REJECT: &str = "no";

const HELP: &str = "Send me a question about the server and I will look into it and report back.\n\n\
    /investigate <task> - a long, thorough look that ends in a report\n\
    /watch every 30m <what> - tell you when it changes. Also: every 2h, daily 08:00, or cron\n\
    /watches - what is being watched\n\
    /unwatch <number> - stop watching it\n\
    /review - look over the server now, and suggest improvements\n\
    /memory - what I remember\n\
    /skills - tasks I have saved steps for. /skill <name> shows them\n\
    /status - the latest jobs\n\
    /spending - what I cost, and the limits\n\
    /update - get my newest version\n\
    /help - this message";

pub struct Telegram {
    agent: ureq::Agent,
    api_base: String,
    token: String,
    owner_id: i64,
    data_dir: PathBuf,
    /// When receiving and delivering last worked.
    received: Mutex<Option<Instant>>,
    delivered: Mutex<Option<Instant>>,
}

/// Why a call to Telegram did not work.
#[derive(Debug)]
enum CallError {
    /// Telegram will never accept this request, so trying again is pointless.
    Rejected(String),
    /// Worth trying again later.
    Failed(String),
}

impl CallError {
    fn into_text(self) -> String {
        match self {
            Self::Rejected(text) | Self::Failed(text) => text,
        }
    }
}

#[derive(Deserialize)]
struct Update {
    #[serde(rename = "update_id")]
    id: i64,
    #[serde(default)]
    message: Option<Incoming>,
    #[serde(default)]
    callback_query: Option<Press>,
}

/// A press on a button under one of her messages.
#[derive(Deserialize)]
struct Press {
    id: String,
    from: Party,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    message: Option<Pressed>,
}

#[derive(Deserialize)]
struct Pressed {
    message_id: i64,
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct Incoming {
    message_id: i64,
    #[serde(default)]
    from: Option<Party>,
    chat: Party,
    #[serde(default)]
    text: Option<String>,
}

/// A user or a chat. In a private chat both have the same ID.
#[derive(Deserialize)]
struct Party {
    id: i64,
}

#[derive(Debug, PartialEq)]
enum Action<'a> {
    Ignore,
    Help,
    Status,
    Spending,
    Update,
    Memory,
    Skills,
    Skill(&'a str),
    Watch(&'a str),
    Watches,
    Unwatch(&'a str),
    NotText,
    Job(Kind, &'a str),
}

/// Decides what a message asks for. Only the owner, in their private chat
/// with the bot, is ever answered.
fn action(owner_id: i64, message: &Incoming) -> Action<'_> {
    let from_owner = message
        .from
        .as_ref()
        .is_some_and(|from| from.id == owner_id);
    if !from_owner || message.chat.id != owner_id {
        return Action::Ignore;
    }
    match message.text.as_deref().map(str::trim) {
        None | Some("") => Action::NotText,
        Some("/start" | "/help") => Action::Help,
        Some("/status") => Action::Status,
        Some("/spending") => Action::Spending,
        Some("/update") => Action::Update,
        Some("/watches") => Action::Watches,
        Some("/memory") => Action::Memory,
        Some("/skills" | "/skill") => Action::Skills,
        Some(text) if let Some(name) = after_command(text, "/skill") => Action::Skill(name),
        Some(text) if let Some(rest) = after_command(text, "/watch") => Action::Watch(rest),
        Some(text) if let Some(rest) = after_command(text, "/unwatch") => Action::Unwatch(rest),
        Some(text) => match Kind::of_message(text) {
            (_, "") => Action::Help,
            (kind, request) => Action::Job(kind, request),
        },
    }
}

impl Telegram {
    /// Returns `None` when neither setting is there: Wren then works over the
    /// CLI only. Setting just one of them is a mistake worth stopping for.
    pub fn from_settings(data_dir: &Path) -> Result<Option<Self>, String> {
        let token = settings::required("WREN_TELEGRAM_TOKEN");
        let owner_id = settings::required("WREN_TELEGRAM_OWNER_ID");
        if token.is_err() && owner_id.is_err() {
            return Ok(None);
        }
        let owner_id = owner_id?;
        let owner_id = owner_id.parse().map_err(|_| {
            format!("WREN_TELEGRAM_OWNER_ID is not a numeric Telegram user ID: '{owner_id}'")
        })?;
        Ok(Some(Self {
            agent: ureq::Agent::config_builder()
                .timeout_global(Some(REQUEST_TIMEOUT))
                .http_status_as_error(false)
                .build()
                .into(),
            api_base: settings::get("WREN_TELEGRAM_API_BASE")
                .unwrap_or_else(|| DEFAULT_API_BASE.to_owned()),
            token: token?,
            owner_id,
            data_dir: data_dir.to_owned(),
            received: Mutex::new(None),
            delivered: Mutex::new(None),
        }))
    }

    /// Queues the owner's messages as they come in. Never returns.
    pub fn receive(&self, queue: &Queue) -> Infallible {
        let mut offset = 0;
        keep_going("receive", Duration::ZERO, || {
            self.poll(queue, &mut offset)?;
            worked(&self.received);
            Ok(())
        })
    }

    /// Sends finished jobs back as they come up. Never returns.
    pub fn deliver(&self, queue: &Queue) -> Infallible {
        keep_going("deliver", DELIVER_WAIT, || {
            self.deliver_finished(queue)?;
            self.deliver_suggestions(queue)?;
            self.deliver_spending_news(queue)?;
            self.deliver_notices(queue)?;
            worked(&self.delivered);
            Ok(())
        })
    }

    /// Whether messages have been coming in and going out lately.
    pub fn is_connected(&self) -> bool {
        [&self.received, &self.delivered].into_iter().all(|last| {
            let last = *last.lock().unwrap_or_else(PoisonError::into_inner);
            last.is_some_and(|last| last.elapsed() < CONTACT)
        })
    }

    fn poll(&self, queue: &Queue, offset: &mut i64) -> Result<(), String> {
        let request = json!({
            "offset": *offset,
            "timeout": POLL_SECONDS,
            "allowed_updates": ["message", "callback_query"],
        });
        let result = self
            .call("getUpdates", &request)
            .map_err(CallError::into_text)?;
        let updates: Vec<Update> = serde_json::from_value(result)
            .map_err(|error| format!("unexpected updates: {error}"))?;

        for update in updates {
            if let Some(message) = &update.message {
                self.handle(queue, message)?;
            }
            if let Some(press) = &update.callback_query {
                self.handle_press(queue, press);
            }
            // Only now: a message that could not be queued is fetched again.
            *offset = update.id + 1;
        }
        Ok(())
    }

    fn handle(&self, queue: &Queue, message: &Incoming) -> Result<(), String> {
        let answer = match action(self.owner_id, message) {
            Action::Ignore => {
                let sender = message
                    .from
                    .as_ref()
                    .map_or(message.chat.id, |from| from.id);
                eprintln!("telegram: ignored a message from user {sender}, who is not the owner");
                return Ok(());
            }
            Action::Help => HELP.to_owned(),
            Action::NotText => "I can only read text messages for now.".to_owned(),
            // Sent again after a restart, this could add the same watch twice.
            // That is easy to see and undo, so it is not worth a safeguard.
            Action::Watch(text) => watches::add(queue, text).unwrap_or_else(|error| error),
            Action::Watches => watches::overview(queue)?,
            Action::Unwatch(id) => match id.parse() {
                Ok(id) if watches::remove(queue, id)? => format!("Watch {id} removed."),
                _ => "There is no such watch. /watches shows their numbers.".to_owned(),
            },
            Action::Memory => truncate(&memory::overview(&self.data_dir), MAX_LONG_CHARS),
            Action::Skills => truncate(&skills::overview(&self.data_dir), MAX_LONG_CHARS),
            Action::Skill(name) => match skills::load(&self.data_dir, name) {
                Some(text) => truncate(&text, MAX_LONG_CHARS),
                None => "There is no such skill. /skills shows their names.".to_owned(),
            },
            Action::Spending => Limits::from_settings()
                .and_then(|limits| spending::overview(queue, limits))
                .unwrap_or_else(|error| error),
            // Sent again after a restart, this only finds nothing new.
            Action::Update => update::request(&self.data_dir),
            Action::Status => status(&queue.list(STATUS_JOBS)?),
            Action::Job(kind, request) => {
                match queue.enqueue_message(request, message.message_id, kind)? {
                    Some(id) if kind.is_long() => {
                        format!("Job {id} queued. This can take a while; you get a report.")
                    }
                    Some(id) => format!("Job {id} queued."),
                    // Telegram sent it again after a restart.
                    None => return Ok(()),
                }
            }
        };
        // The job is safely queued, so a lost acknowledgement is no reason to
        // go through the message again.
        if let Err(error) = self.send_text(Some(message.message_id), &answer) {
            eprintln!("telegram: could not reply: {}", error.into_text());
        }
        Ok(())
    }

    fn deliver_finished(&self, queue: &Queue) -> Result<(), String> {
        for (job, message_id) in queue.undelivered()? {
            match self.send_result(&job, message_id) {
                Ok(()) => eprintln!("job {}: delivered", job.id),
                Err(CallError::Rejected(error)) => {
                    eprintln!("job {}: Telegram refused the result: {error}", job.id);
                }
                Err(CallError::Failed(error)) => return Err(error),
            }
            queue.mark_delivered(job.id)?;
        }
        Ok(())
    }

    /// Says once that a spending limit is nearly used up, and once that it is,
    /// so silence is no riddle.
    fn deliver_spending_news(&self, queue: &Queue) -> Result<(), String> {
        let Some((key, news)) = spending::unsent_news(queue, Limits::from_settings()?)? else {
            return Ok(());
        };
        match self.send_text(None, &news) {
            Ok(()) => {}
            Err(CallError::Rejected(error)) => {
                eprintln!("spending: Telegram refused the news: {error}");
            }
            Err(CallError::Failed(error)) => return Err(error),
        }
        spending::mark_sent(queue, &key)
    }

    fn deliver_notices(&self, queue: &Queue) -> Result<(), String> {
        for (key, text) in notices::unsent(queue)? {
            match self.send_text(None, &truncate(&text, MAX_LONG_CHARS)) {
                Ok(()) => {}
                Err(CallError::Rejected(error)) => {
                    eprintln!("notice {key}: Telegram refused it: {error}");
                }
                Err(CallError::Failed(error)) => return Err(error),
            }
            notices::mark_sent(queue, &key)?;
        }
        Ok(())
    }

    /// Sends each suggestion with two buttons to judge it.
    fn deliver_suggestions(&self, queue: &Queue) -> Result<(), String> {
        for suggestion in suggestions::unsent(queue)? {
            let button = |text: &str, verdict: &str| {
                let data = format!("memory {} {verdict}", suggestion.id);
                json!({"text": text, "callback_data": data})
            };
            let request = json!({
                "chat_id": self.owner_id,
                "text": truncate(
                    &format!("{}\n\n{}", suggestion.question(), suggestion.details()),
                    MAX_LONG_CHARS,
                ),
                "reply_markup": {"inline_keyboard": [
                    [button("Approve", APPROVE), button("Reject", REJECT)],
                ]},
            });
            match self.call("sendMessage", &request) {
                Ok(_) => {}
                Err(CallError::Rejected(error)) => {
                    eprintln!("suggestion {}: Telegram refused it: {error}", suggestion.id);
                }
                Err(CallError::Failed(error)) => return Err(error),
            }
            suggestions::mark_sent(queue, suggestion.id)?;
        }
        Ok(())
    }

    /// Carries out a press on Approve or Reject. Judging twice is harmless,
    /// so a press that arrives again after a restart is too.
    fn handle_press(&self, queue: &Queue, press: &Press) {
        if press.from.id != self.owner_id {
            eprintln!(
                "telegram: ignored a button pressed by user {}",
                press.from.id
            );
            return;
        }
        let said = match press.data.as_deref().and_then(read_press) {
            Some((id, approve)) => match suggestions::judge(queue, &self.data_dir, id, approve) {
                Ok(said) => said,
                // Keeps the buttons, since the suggestion still waits.
                Err(error) => {
                    let text = format!("That did not work: {error}.");
                    let asked = press.message.as_ref().map(|message| message.message_id);
                    let answer = json!({"callback_query_id": press.id});
                    let sent = self
                        .call("answerCallbackQuery", &answer)
                        .map(drop)
                        .and(self.send_text(asked, &text));
                    if let Err(error) = sent {
                        eprintln!("telegram: could not reply: {}", error.into_text());
                    }
                    return;
                }
            },
            None => "I do not know this button.".to_owned(),
        };

        let mut calls = vec![(
            "answerCallbackQuery",
            json!({"callback_query_id": press.id}),
        )];
        // Puts the outcome under the suggestion, and takes the buttons away.
        if let Some(message) = &press.message {
            let before = message.text.as_deref().unwrap_or_default();
            calls.push((
                "editMessageText",
                json!({
                    "chat_id": self.owner_id,
                    "message_id": message.message_id,
                    "text": format!("{before}\n\n{said}"),
                }),
            ));
        }
        for (method, request) in calls {
            if let Err(error) = self.call(method, &request) {
                eprintln!("telegram {method}: {}", error.into_text());
            }
        }
    }

    fn send_result(&self, job: &Job, message_id: Option<i64>) -> Result<(), CallError> {
        let summary = summary(job);
        let answer = job.answer.as_deref().unwrap_or_default().trim();
        let text = if answer.is_empty() {
            summary.clone()
        } else {
            format!("{answer}\n\n{summary}")
        };
        if text.encode_utf16().count() <= MAX_MESSAGE_UNITS {
            self.send_text(message_id, &text)
        } else {
            self.send_file(
                message_id,
                &format!("job-{}.md", job.id),
                answer,
                &format!("The answer is long, so it is in the file.\n{summary}"),
            )
        }
    }

    fn send_text(&self, reply_to: Option<i64>, text: &str) -> Result<(), CallError> {
        let mut request = json!({
            "chat_id": self.owner_id,
            "text": text,
            "link_preview_options": {"is_disabled": true},
        });
        if let Some(message_id) = reply_to {
            request["reply_parameters"] = reply_parameters(message_id);
        }
        self.call("sendMessage", &request).map(|_| ())
    }

    fn send_file(
        &self,
        reply_to: Option<i64>,
        name: &str,
        content: &str,
        caption: &str,
    ) -> Result<(), CallError> {
        let owner_id = self.owner_id.to_string();
        let reply = reply_to.map(|id| reply_parameters(id).to_string());
        let mut fields = vec![("chat_id", owner_id.as_str()), ("caption", caption)];
        if let Some(reply) = &reply {
            fields.push(("reply_parameters", reply));
        }
        let (boundary, body) = multipart(&fields, name, content);
        let response = self
            .agent
            .post(self.url("sendDocument"))
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .send(body.as_bytes());
        self.read(response).map(|_| ())
    }

    fn call(&self, method: &str, request: &Value) -> Result<Value, CallError> {
        self.read(self.agent.post(self.url(method)).send_json(request))
    }

    fn url(&self, method: &str) -> String {
        format!(
            "{}/bot{}/{method}",
            self.api_base.trim_end_matches('/'),
            self.token
        )
    }

    fn read(
        &self,
        response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<Value, CallError> {
        // The token is part of the URL, so keep it out of every error text.
        let failed = |error: ureq::Error| {
            CallError::Failed(error.to_string().replace(&self.token, "[token]"))
        };
        let mut response = response.map_err(failed)?;
        let status = response.status();
        let text = response.body_mut().read_to_string().map_err(failed)?;

        let mut body: Value = serde_json::from_str(&text).unwrap_or_default();
        if status.is_success() && body["ok"] == true {
            return Ok(body["result"].take());
        }
        let error = format!(
            "Telegram returned {status}: {}",
            body["description"].as_str().unwrap_or("no description")
        );
        Err(if status.as_u16() == 400 {
            CallError::Rejected(error)
        } else {
            CallError::Failed(error)
        })
    }
}

fn worked(last: &Mutex<Option<Instant>>) {
    *last.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
}

/// Runs `step` forever, pausing longer after each failure in a row.
fn keep_going(
    name: &str,
    pause: Duration,
    mut step: impl FnMut() -> Result<(), String>,
) -> Infallible {
    let mut retry = FIRST_RETRY;
    loop {
        match step() {
            Ok(()) => {
                retry = FIRST_RETRY;
                thread::sleep(pause);
            }
            Err(error) => {
                eprintln!(
                    "telegram {name}: {error}; trying again in {} s",
                    retry.as_secs()
                );
                thread::sleep(retry);
                retry = (retry * 2).min(LAST_RETRY);
            }
        }
    }
}

fn reply_parameters(message_id: i64) -> Value {
    json!({"message_id": message_id, "allow_sending_without_reply": true})
}

/// One or two lines on how the job went, to go under its answer.
fn summary(job: &Job) -> String {
    let note = truncate(job.note.as_deref().unwrap_or_default(), MAX_NOTE_CHARS);
    if let Some(watch_id) = job.watch_id {
        let watch = format!("watch {watch_id}: {}", job.request);
        return if job.status == FAILED {
            format!("I cannot check {watch}\n{note}")
        } else {
            format!("[{watch}]")
        };
    }
    if job.status == FAILED {
        let hint = job.retry_hint().map(|hint| format!("\n{hint}"));
        return format!("Job {} failed: {note}{}", job.id, hint.unwrap_or_default());
    }
    let used = format!(
        "[job {}, turns: {}, cost: ${:.4}]",
        job.id,
        job.turns.unwrap_or(0),
        job.cost_usd.unwrap_or(0.0)
    );
    if note.is_empty() {
        used
    } else {
        format!("Stopped early: {note}\n{used}")
    }
}

/// Reads a button's data back: the suggestion, and whether to approve it.
fn read_press(data: &str) -> Option<(i64, bool)> {
    let (id, verdict) = data.strip_prefix("memory ")?.split_once(' ')?;
    let approve = match verdict {
        APPROVE => true,
        REJECT => false,
        _ => return None,
    };
    Some((id.parse().ok()?, approve))
}

fn status(jobs: &[Job]) -> String {
    if jobs.is_empty() {
        return "No jobs yet.".to_owned();
    }
    let lines: Vec<String> = jobs
        .iter()
        .map(|job| {
            let so_far = match job.turns {
                Some(turns) if job.status == RUNNING => format!(", {turns} step(s) so far"),
                _ => String::new(),
            };
            format!("{} {}{so_far}: {}", job.id, job.status, job.short_request())
        })
        .collect();
    lines.join("\n")
}

/// A form with some text fields and one text file, and its boundary.
fn multipart(fields: &[(&str, &str)], file_name: &str, content: &str) -> (String, String) {
    // The boundary must not appear inside the form itself.
    let mut boundary = "wren-form".to_owned();
    while content.contains(&boundary) || fields.iter().any(|(_, value)| value.contains(&boundary)) {
        boundary.push('x');
    }

    let fields: Vec<String> = fields
        .iter()
        .map(|(name, value)| {
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
        })
        .collect();
    let fields = fields.concat();
    let body = format!(
        "{fields}--{boundary}\r\nContent-Disposition: form-data; name=\"document\"; \
         filename=\"{file_name}\"\r\nContent-Type: text/markdown; charset=utf-8\r\n\r\n\
         {content}\r\n--{boundary}--\r\n"
    );
    (boundary, body)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Action, Incoming, Kind, action, multipart, read_press};

    const OWNER: i64 = 42;

    fn message(from: i64, chat: i64, text: Option<&str>) -> Incoming {
        serde_json::from_value(json!({
            "message_id": 1, "from": {"id": from}, "chat": {"id": chat}, "text": text,
        }))
        .expect("a valid message")
    }

    #[test]
    fn only_the_owner_in_their_private_chat_is_answered() {
        let asked = message(OWNER, OWNER, Some(" disk? "));
        assert_eq!(action(OWNER, &asked), Action::Job(Kind::Ask, "disk?"));

        let stranger = message(7, 7, Some("disk?"));
        assert_eq!(action(OWNER, &stranger), Action::Ignore);
        let group = message(OWNER, -100, Some("disk?"));
        assert_eq!(action(OWNER, &group), Action::Ignore);

        let mut anonymous = message(OWNER, OWNER, Some("disk?"));
        anonymous.from = None;
        assert_eq!(action(OWNER, &anonymous), Action::Ignore);
    }

    #[test]
    fn commands_and_messages_without_text() {
        let cases = [
            (Some("/start"), Action::Help),
            (Some("/help"), Action::Help),
            (Some("/status"), Action::Status),
            (Some("/watches"), Action::Watches),
            (Some("/update"), Action::Update),
            (Some("/memory"), Action::Memory),
            (Some("/skills"), Action::Skills),
            (Some("/skill check-disk"), Action::Skill("check-disk")),
            (Some("/watch every 5m x"), Action::Watch("every 5m x")),
            (Some("/watch"), Action::Watch("")),
            (Some("/unwatch 3"), Action::Unwatch("3")),
            (Some("/investigate"), Action::Help),
            (
                Some("/investigate the disk"),
                Action::Job(Kind::Investigate, "the disk"),
            ),
            (
                Some("/etc is full?"),
                Action::Job(Kind::Ask, "/etc is full?"),
            ),
            (Some("  "), Action::NotText),
            (None, Action::NotText),
        ];
        for (text, expected) in cases {
            assert_eq!(action(OWNER, &message(OWNER, OWNER, text)), expected);
        }
    }

    #[test]
    fn button_data() {
        assert_eq!(read_press("memory 12 yes"), Some((12, true)));
        assert_eq!(read_press("memory 12 no"), Some((12, false)));
        for data in ["", "memory 12", "memory x yes", "memory 12 maybe", "12 yes"] {
            assert_eq!(read_press(data), None, "{data}");
        }
    }

    #[test]
    fn the_form_boundary_never_appears_in_the_content() {
        let (boundary, body) = multipart(&[("chat_id", "42")], "job-1.md", "a wren-form b");
        assert_eq!(boundary, "wren-formx");
        assert!(body.contains("filename=\"job-1.md\""));
        assert!(body.ends_with("a wren-form b\r\n--wren-formx--\r\n"));
    }
}
