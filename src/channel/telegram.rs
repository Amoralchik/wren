//! The Telegram bot chat.
//!
//! Three loops, each on its own thread: `receive` long-polls for messages and
//! queues them, `show` lets the owner watch her work, and `deliver` sends
//! finished jobs back. What still has to be sent
//! lives in the job table, so a restart or an outage loses nothing.

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::access::{self, Lasts};
use crate::agent::truncate;
use crate::jobs::queue::{
    ASKING, DONE, FAILED, Job, Kind, Queue, RUNNING, Replied, Watched, after_command, duration,
};
use crate::jobs::steps::{self, Step};
use crate::markup;
use crate::memory;
use crate::notices;
use crate::settings;
use crate::skills;
use crate::spending::{self, Limits};
use crate::suggestions;
use crate::triggers;
use crate::update;
use crate::watches;

const DEFAULT_API_BASE: &str = "https://api.telegram.org";
/// How long Telegram holds a poll open while there is nothing new.
const POLL_SECONDS: u64 = 50;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(POLL_SECONDS + 15);
const DELIVER_WAIT: Duration = Duration::from_secs(1);
const SHOW_WAIT: Duration = Duration::from_secs(1);
/// Telegram shows "typing" for five seconds at a time.
const TYPING: Duration = Duration::from_secs(4);
/// A quick answer needs no message on how it is going.
const SHOW_AFTER_SECONDS: i64 = 3;
const SHOWN_STEPS: usize = 6;
const FIRST_RETRY: Duration = Duration::from_secs(1);
const LAST_RETRY: Duration = Duration::from_secs(60);
/// Without contact for this long, the chat counts as down. A quiet poll takes
/// almost a minute, and a short outage is no news.
const CONTACT: Duration = Duration::from_mins(5);
/// Telegram's limit for one message, in UTF-16 units.
const MAX_MESSAGE_UNITS: usize = 4096;
/// The same for the text under a file.
const MAX_CAPTION_UNITS: usize = 1024;
const CUT: &str = "\n[cut to fit in one message]";
const MAX_NOTE_CHARS: usize = 500;
const STATUS_JOBS: u32 = 5;
const APPROVE: &str = "yes";
const REJECT: &str = "no";
const ONCE: &str = "once";
const CHAT: &str = "chat";
const RETRY: &str = "retry ";

/// How much of an answer that went as a file is quoted.
const MAX_QUOTED_CHARS: usize = 4000;

const HELP: &str = "Send me a question about the server and I will look into it and report back. \
    I remember our conversation until you send /new, or are quiet for 6 hours. \
    Reply to one of my messages to ask about it.\n\n\
    /new - start a new conversation\n\
    /investigate <task> - a long, thorough look that ends in a report\n\
    /watch every 30m <what> - tell you when it changes. Also: every 2h, daily 08:00, or cron\n\
    /watches - what is being watched\n\
    /unwatch <number> - stop watching it\n\
    /triggers - what I do by myself when something happens. Just ask me to set one up\n\
    /untrigger <number> - stop doing it\n\
    /allow run <command>, /allow read <folder> - let me use it. I ask you for how long\n\
    /allowed - commands and folders you allowed me here\n\
    /disallow <number> - take that back\n\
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
    /// What a file has instead of a text.
    #[serde(default)]
    caption: Option<String>,
}

/// Something the owner must get all of, as a message or else as a file.
struct Whole<'a> {
    text: &'a str,
    file_name: &'a str,
    /// What goes in the file, and what under it.
    content: &'a str,
    caption: &'a str,
    buttons: Option<Value>,
    /// The text with its formatting, if it has any.
    html: Option<String>,
}

#[derive(Deserialize)]
struct Incoming {
    message_id: i64,
    #[serde(default)]
    from: Option<Party>,
    chat: Party,
    #[serde(default)]
    text: Option<String>,
    /// What a file has instead of a text.
    #[serde(default)]
    caption: Option<String>,
    #[serde(default)]
    document: Option<Document>,
    #[serde(default)]
    reply_to_message: Option<Box<Incoming>>,
    /// The part of that message which the owner picked, if any.
    #[serde(default)]
    quote: Option<Quote>,
}

#[derive(Deserialize)]
struct Document {
    #[serde(default)]
    file_name: Option<String>,
}

#[derive(Deserialize)]
struct Quote {
    text: String,
}

impl Incoming {
    /// The job that this message is the result of: from the name of the file,
    /// or from the last line of the text. That is how messages were marked
    /// before the database knew them, see `Queue::job_of_result`.
    fn job(&self) -> Option<i64> {
        if let Some(document) = &self.document {
            let name = document.file_name.as_deref()?;
            return name.strip_prefix("job-")?.strip_suffix(".md")?.parse().ok();
        }
        let last = self.text.as_deref()?.lines().last()?;
        let (number, _) = last.strip_prefix("[job ")?.split_once(',')?;
        number.parse().ok()
    }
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
    New,
    Status,
    Spending,
    Update,
    Memory,
    Skills,
    Skill(&'a str),
    Watch(&'a str),
    Watches,
    Unwatch(&'a str),
    Triggers,
    Untrigger(&'a str),
    Allow(&'a str),
    Allowed,
    Disallow(&'a str),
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
        Some("/new") => Action::New,
        Some("/status") => Action::Status,
        Some("/spending") => Action::Spending,
        Some("/update") => Action::Update,
        Some("/watches") => Action::Watches,
        Some("/triggers") => Action::Triggers,
        Some("/allowed") => Action::Allowed,
        Some("/memory") => Action::Memory,
        Some("/skills" | "/skill") => Action::Skills,
        Some(text) if let Some(name) = after_command(text, "/skill") => Action::Skill(name),
        Some(text) if let Some(rest) = after_command(text, "/watch") => Action::Watch(rest),
        Some(text) if let Some(rest) = after_command(text, "/unwatch") => Action::Unwatch(rest),
        Some(text) if let Some(rest) = after_command(text, "/untrigger") => Action::Untrigger(rest),
        Some(text) if let Some(rest) = after_command(text, "/allow") => Action::Allow(rest),
        Some(text) if let Some(rest) = after_command(text, "/disallow") => Action::Disallow(rest),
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
            // Trouble with one kind must not hold up the others.
            let sent = [
                self.deliver_finished(queue),
                self.deliver_suggestions(queue),
                self.deliver_spending_news(queue),
                self.deliver_notices(queue),
            ];
            sent.into_iter().collect::<Result<(), String>>()?;
            worked(&self.delivered);
            Ok(())
        })
    }

    /// Lets the owner watch what she is working on. Never returns.
    pub fn show(&self, queue: &Queue) -> Infallible {
        let mut shown = HashMap::new();
        let mut typed = None;
        keep_going("show", SHOW_WAIT, || {
            self.show_work(queue, &mut shown, &mut typed)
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
            Action::New => {
                queue.end_conversation()?;
                "This is a new conversation. Reply to an older answer to go back to that one."
                    .to_owned()
            }
            Action::NotText => "I can only read text messages for now.".to_owned(),
            // Sent again after a restart, this could add the same watch twice.
            // That is easy to see and undo, so it is not worth a safeguard.
            Action::Watch(text) => watches::add(queue, text).unwrap_or_else(|error| error),
            Action::Watches => watches::overview(queue)?,
            Action::Unwatch(id) => match id.parse() {
                Ok(id) if watches::remove(queue, id)? => format!("Watch {id} removed."),
                _ => "There is no such watch. /watches shows their numbers.".to_owned(),
            },
            Action::Triggers => triggers::overview(queue)?,
            Action::Untrigger(id) => match id.parse() {
                Ok(id) if triggers::remove(queue, id)? => format!("Trigger {id} removed."),
                _ => "There is no such trigger. /triggers shows their numbers.".to_owned(),
            },
            Action::Allow(what) => access::ask(queue, &self.data_dir, what)?,
            Action::Allowed => access::overview(queue)?,
            Action::Disallow(id) => match id.parse() {
                Ok(id) if access::remove(queue, &self.data_dir, id)? => {
                    format!("{id} is no longer allowed.")
                }
                _ => "I have no such permission. /allowed shows their numbers.".to_owned(),
            },
            Action::Memory => memory::overview(&self.data_dir),
            Action::Skills => skills::overview(&self.data_dir),
            Action::Skill(name) => match skills::load(&self.data_dir, name) {
                Some(text) => text,
                None => "There is no such skill. /skills shows their names.".to_owned(),
            },
            Action::Spending => Limits::from_settings()
                .and_then(|limits| spending::overview(queue, limits))
                .unwrap_or_else(|error| error),
            // Sent again after a restart, this only finds nothing new.
            Action::Update => update::request(&self.data_dir),
            Action::Status => status(&queue.list(STATUS_JOBS)?),
            Action::Job(kind, request) => {
                let replied = replied(queue, message)?;
                let id =
                    queue.enqueue_message(request, message.message_id, kind, replied.as_ref())?;
                // Otherwise Telegram sent it again after a restart.
                if id.is_some()
                    && let Err(error) = self.type_along()
                {
                    eprintln!("telegram: {}", error.into_text());
                }
                return Ok(());
            }
        };
        // The job is safely queued, so a lost acknowledgement is no reason to
        // go through the message again.
        if let Err(error) = self.send_text(Some(message.message_id), &answer) {
            eprintln!("telegram: could not reply: {}", error.into_text());
        }
        Ok(())
    }

    fn type_along(&self) -> Result<(), CallError> {
        let request = json!({"chat_id": self.owner_id, "action": "typing"});
        self.call("sendChatAction", &request).map(drop)
    }

    /// Keeps one message per job up to date with what she is doing, and takes
    /// it away once the result is there. `shown` holds what each one says,
    /// `typed` when Telegram last heard that she is typing.
    fn show_work(
        &self,
        queue: &Queue,
        shown: &mut HashMap<i64, String>,
        typed: &mut Option<Instant>,
    ) -> Result<(), String> {
        let watched = queue.watched()?;
        shown.retain(|id, _| watched.iter().any(|w| w.job.id == *id));
        if watched.iter().any(|w| w.job.status == RUNNING)
            && typed.is_none_or(|typed| typed.elapsed() >= TYPING)
        {
            self.type_along().map_err(CallError::into_text)?;
            *typed = Some(Instant::now());
        }
        for work in watched {
            let id = work.job.id;
            let request = json!({"chat_id": self.owner_id, "message_id": work.progress});
            if work.delivered {
                // Refused when the owner deleted it already.
                if let Err(CallError::Failed(error)) = self.call("deleteMessage", &request) {
                    return Err(error);
                }
                queue.set_progress_message(id, None)?;
                continue;
            }
            let Some(text) = progress_text(&work, &steps::read(&self.data_dir, id)) else {
                continue;
            };
            if shown.get(&id) == Some(&text) {
                continue;
            }
            let sent = if work.progress.is_some() {
                let mut request = request;
                request["text"] = json!(text);
                request["parse_mode"] = json!("HTML");
                self.call("editMessageText", &request).map(|_| None)
            } else {
                self.call(
                    "sendMessage",
                    &json!({
                        "chat_id": self.owner_id,
                        "text": text,
                        "parse_mode": "HTML",
                        "disable_notification": true,
                        "reply_parameters": reply_parameters(work.asked),
                    }),
                )
                .map(|sent| sent["message_id"].as_i64())
            };
            match sent {
                Ok(Some(message_id)) => queue.set_progress_message(id, Some(message_id))?,
                // Refused when it says the same already, or is gone.
                Ok(None) | Err(CallError::Rejected(_)) => {}
                Err(CallError::Failed(error)) => return Err(error),
            }
            shown.insert(id, text);
        }
        Ok(())
    }

    /// Only what Telegram accepted counts as delivered. One result that it
    /// refuses is tried again later, and does not hold up the others.
    fn deliver_finished(&self, queue: &Queue) -> Result<(), String> {
        let mut refused = Ok(());
        for (job, message_id) in queue.undelivered()? {
            match self.send_result(&job, message_id) {
                Ok(sent) => {
                    eprintln!("job {}: delivered", job.id);
                    if let Some(sent) = sent {
                        queue.remember_result(sent, job.id)?;
                    }
                }
                Err(CallError::Rejected(error)) => {
                    refused = Err(format!("the result of job {} was refused: {error}", job.id));
                    continue;
                }
                Err(CallError::Failed(error)) => return Err(error),
            }
            queue.mark_delivered(job.id)?;
        }
        refused
    }

    /// Says once that a spending limit is nearly used up, and once that it is,
    /// so silence is no riddle.
    fn deliver_spending_news(&self, queue: &Queue) -> Result<(), String> {
        let Some((key, news)) = spending::unsent_news(queue, Limits::from_settings()?)? else {
            return Ok(());
        };
        self.send_text(None, &news).map_err(CallError::into_text)?;
        spending::mark_sent(queue, &key)
    }

    fn deliver_notices(&self, queue: &Queue) -> Result<(), String> {
        for (key, text) in notices::unsent(queue)? {
            // Telegram would refuse a message without any text forever.
            if !text.trim().is_empty() {
                self.send_text(None, &text).map_err(CallError::into_text)?;
            }
            notices::mark_sent(queue, &key)?;
        }
        Ok(())
    }

    /// Sends each suggestion with two buttons to judge it, and all of it:
    /// nothing is approved unseen.
    fn deliver_suggestions(&self, queue: &Queue) -> Result<(), String> {
        for suggestion in suggestions::unsent(queue)? {
            let button = |text: &str, verdict: &str| {
                let data = format!("memory {} {verdict}", suggestion.id);
                json!({"text": text, "callback_data": data})
            };
            let (question, mut details) = (suggestion.question(), suggestion.details());
            let mut buttons = vec![vec![button("Approve", APPROVE), button("Reject", REJECT)]];
            if suggestion.is_access() {
                details.push_str("\n\nFor how long?");
                buttons = vec![
                    vec![button("Once", ONCE), button("This conversation", CHAT)],
                    vec![button("Always", APPROVE), button("No", REJECT)],
                ];
            }
            let whole = Whole {
                text: &format!("{question}\n\n{details}"),
                file_name: &format!("suggestion-{}.md", suggestion.id),
                content: &details,
                caption: &format!("{question}\nIt is long, so all of it is in the file."),
                buttons: Some(json!({"inline_keyboard": buttons})),
                html: None,
            };
            self.send_whole(None, &whole)
                .map_err(CallError::into_text)?;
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
        let retry = press.data.as_deref().and_then(|d| d.strip_prefix(RETRY));
        if let Some(id) = retry {
            self.retry(queue, press, id);
            return;
        }
        let said = match press.data.as_deref().and_then(read_press) {
            Some((id, word)) => match suggestions::judge_for(queue, &self.data_dir, id, word) {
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
            let (method, name, before, max) = match (&message.text, &message.caption) {
                (None, Some(caption)) => {
                    ("editMessageCaption", "caption", caption, MAX_CAPTION_UNITS)
                }
                (text, _) => {
                    let text = text.as_ref().unwrap_or(const { &String::new() });
                    ("editMessageText", "text", text, MAX_MESSAGE_UNITS)
                }
            };
            let mut request = json!({
                "chat_id": self.owner_id,
                "message_id": message.message_id,
            });
            request[name] = json!(with_outcome(before, &said, max));
            calls.push((method, request));
        }
        for (method, request) in calls {
            if let Err(error) = self.call(method, &request) {
                eprintln!("telegram {method}: {}", error.into_text());
            }
        }
    }

    /// Carries out a press on Try again, and takes the button away.
    fn retry(&self, queue: &Queue, press: &Press, id: &str) {
        let said = match id.parse().map(|id| queue.retry(id)) {
            Ok(Ok(true)) => "Trying again.".to_owned(),
            Ok(Err(error)) => format!("That did not work: {}", truncate(&error, 100)),
            _ => "There is nothing to try again here.".to_owned(),
        };
        let mut calls = vec![(
            "answerCallbackQuery",
            json!({"callback_query_id": press.id, "text": said}),
        )];
        if let Some(message) = &press.message {
            let request = json!({"chat_id": self.owner_id, "message_id": message.message_id});
            calls.push(("editMessageReplyMarkup", request));
        }
        for (method, request) in calls {
            if let Err(error) = self.call(method, &request) {
                eprintln!("telegram {method}: {}", error.into_text());
            }
        }
    }

    /// Returns the ID of the message it is in.
    fn send_result(&self, job: &Job, message_id: Option<i64>) -> Result<Option<i64>, CallError> {
        let summary = summary(job);
        let answer = job.answer.as_deref().unwrap_or_default().trim();
        let text = if answer.is_empty() {
            summary.clone()
        } else {
            format!("{answer}\n\n{summary}")
        };
        // A check comes again by itself.
        let can_retry = job.status == FAILED && job.watch_id.is_none();
        let html = if answer.is_empty() {
            markup::escape(&summary)
        } else {
            let summary = markup::escape(&summary);
            format!("{}\n\n<i>{summary}</i>", markup::html(answer))
        };
        let whole = Whole {
            text: &text,
            file_name: if job.kind.is_long() {
                "report.md"
            } else {
                "answer.md"
            },
            content: if answer.is_empty() { &text } else { answer },
            caption: &if units(&text) > MAX_MESSAGE_UNITS {
                format!("The answer is long, so it is in the file.\n{summary}")
            } else {
                summary
            },
            buttons: can_retry.then(|| {
                let data = format!("{RETRY}{}", job.id);
                json!({"inline_keyboard": [[{"text": "Try again", "callback_data": data}]]})
            }),
            html: Some(html),
        };
        self.send_whole(message_id, &whole)
    }

    /// Sends a message, without its formatting when that is refused, or a
    /// file when it is too long or refused as well.
    fn send_whole(&self, reply_to: Option<i64>, whole: &Whole) -> Result<Option<i64>, CallError> {
        if units(whole.text) <= MAX_MESSAGE_UNITS {
            let html = whole.html.as_deref().map(|html| (html, true));
            for (text, is_html) in html.into_iter().chain([(whole.text, false)]) {
                match self.send_message(reply_to, text, is_html, whole.buttons.as_ref()) {
                    Err(CallError::Rejected(error)) => {
                        eprintln!("telegram: {} was refused: {error}", whole.file_name);
                    }
                    sent => return sent,
                }
            }
        }
        self.send_file(reply_to, whole)
    }

    /// Sends a text, cut when it is too long for one message.
    fn send_text(&self, reply_to: Option<i64>, text: &str) -> Result<(), CallError> {
        self.send_message(reply_to, &fit(text, MAX_MESSAGE_UNITS), false, None)
            .map(drop)
    }

    fn send_message(
        &self,
        reply_to: Option<i64>,
        text: &str,
        is_html: bool,
        buttons: Option<&Value>,
    ) -> Result<Option<i64>, CallError> {
        let mut request = json!({
            "chat_id": self.owner_id,
            "text": text,
            "link_preview_options": {"is_disabled": true},
        });
        if is_html {
            request["parse_mode"] = json!("HTML");
        }
        if let Some(message_id) = reply_to {
            request["reply_parameters"] = reply_parameters(message_id);
        }
        if let Some(buttons) = buttons {
            request["reply_markup"] = buttons.clone();
        }
        self.call("sendMessage", &request)
            .map(|sent| sent["message_id"].as_i64())
    }

    fn send_file(&self, reply_to: Option<i64>, whole: &Whole) -> Result<Option<i64>, CallError> {
        let owner_id = self.owner_id.to_string();
        let reply = reply_to.map(|id| reply_parameters(id).to_string());
        let caption = fit(whole.caption, MAX_CAPTION_UNITS);
        let buttons = whole.buttons.as_ref().map(Value::to_string);
        let mut fields = vec![("chat_id", owner_id.as_str()), ("caption", &caption)];
        if let Some(reply) = &reply {
            fields.push(("reply_parameters", reply));
        }
        if let Some(buttons) = &buttons {
            fields.push(("reply_markup", buttons));
        }
        let (boundary, body) = multipart(&fields, whole.file_name, whole.content);
        let response = self
            .agent
            .post(self.url("sendDocument"))
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .send(body.as_bytes());
        self.read(response).map(|sent| sent["message_id"].as_i64())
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

/// The length of a text as Telegram counts it. An emoji counts double.
fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Cuts a text to this many units, and says so when it did.
fn fit(text: &str, max: usize) -> String {
    if units(text) <= max {
        return text.to_owned();
    }
    let mut left = max.saturating_sub(units(CUT));
    let kept = text.chars().take_while(|c| {
        let fits = c.len_utf16() <= left;
        left = left.saturating_sub(c.len_utf16());
        fits
    });
    kept.chain(CUT.chars()).collect()
}

/// Puts the outcome under a message. When both are too long for one, more of
/// the outcome stays: it is the news.
fn with_outcome(before: &str, said: &str, max: usize) -> String {
    let said = fit(said, max * 3 / 4);
    let before = fit(before, max - units(&said) - 2);
    format!("{before}\n\n{said}")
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

/// What the owner replies to, if this is a reply.
fn replied(queue: &Queue, message: &Incoming) -> Result<Option<Replied>, String> {
    let Some(to) = &message.reply_to_message else {
        return Ok(None);
    };
    let job = queue.job_of_result(to.message_id)?.or_else(|| to.job());
    let text = if let Some(quote) = &message.quote {
        quote.text.clone()
    } else if let Some(text) = &to.text {
        text.clone()
    } else {
        // The answer is in the file, and all of it is in the database.
        let answer = match job {
            Some(id) => queue.get(id)?.and_then(|job| job.answer),
            None => None,
        };
        answer.map_or_else(
            || to.caption.clone().unwrap_or_default(),
            |answer| truncate(&answer, MAX_QUOTED_CHARS),
        )
    };
    Ok((job.is_some() || !text.is_empty()).then_some(Replied { job, text }))
}

/// What she is doing now, as Telegram takes it. Nothing for a job that has
/// only just begun: many are done before anyone could read it.
fn progress_text(work: &Watched, steps: &[Step]) -> Option<String> {
    let job = &work.job;
    if job.status == ASKING {
        // The question itself is a message of its own.
        let waits = "I need your permission to go on. Please press a button in my question.";
        return work.progress.map(|_| waits.to_owned());
    }
    if job.status != RUNNING {
        let behind = "I am still busy with something else. This is next.";
        return (work.age >= SHOW_AFTER_SECONDS).then(|| behind.to_owned());
    }
    let seconds = job.seconds.unwrap_or(0);
    if seconds < SHOW_AFTER_SECONDS {
        return None;
    }
    let mut lines = Vec::new();
    if job.kind.is_long() {
        lines.push("This can take a while. You get a report at the end.\n".to_owned());
    }
    let hidden = steps.len().saturating_sub(SHOWN_STEPS);
    if hidden > 0 {
        lines.push(format!("<i>{hidden} earlier steps</i>"));
    }
    for step in &steps[hidden..] {
        let doing = markup::escape(&step.doing);
        lines.push(match step.found {
            Some(_) => format!("✓ {doing}"),
            None => format!("▸ <b>{doing}…</b>"),
        });
    }
    if steps.last().is_none_or(|step| step.found.is_some()) {
        lines.push("▸ <b>Thinking…</b>".to_owned());
    }
    // In coarse steps, so the message is not changed every second.
    let time = duration(if seconds < 60 {
        (seconds - seconds % 5).max(SHOW_AFTER_SECONDS)
    } else {
        seconds
    });
    lines.push(format!("\n<i>{time}</i>"));
    Some(lines.join("\n"))
}

/// A few lines on how the job went, to go under its answer.
fn summary(job: &Job) -> String {
    let went = how_it_went(job);
    match job.trigger_id {
        // Nobody asked just now, so say where it comes from.
        Some(id) => format!("Trigger {id}: {}\n{went}", truncate(&job.request, 100)),
        None => went,
    }
}

fn how_it_went(job: &Job) -> String {
    let note = truncate(job.note.as_deref().unwrap_or_default(), MAX_NOTE_CHARS);
    if let Some(watch_id) = job.watch_id {
        let watch = format!("watch {watch_id}: {}", job.request);
        return if job.status == FAILED {
            format!("I cannot check {watch}\n{note}")
        } else {
            format!("Watch {watch_id}: {}", job.request)
        };
    }
    if job.status == FAILED {
        let kept = if job.kind.is_long() {
            "\nMy work so far is kept, so I can go on from there."
        } else {
            ""
        };
        return format!("That did not work: {note}{kept}");
    }
    let used = job.used();
    if note.is_empty() {
        used
    } else {
        format!("Stopped early: {note}\n{used}")
    }
}

/// Reads a button's data back: the suggestion, and for how long to approve it,
/// if at all.
fn read_press(data: &str) -> Option<(i64, Option<Lasts>)> {
    let (id, verdict) = data.strip_prefix("memory ")?.split_once(' ')?;
    let word = match verdict {
        APPROVE => Some(Lasts::Always),
        ONCE => Some(Lasts::Once),
        CHAT => Some(Lasts::Chat),
        REJECT => None,
        _ => return None,
    };
    Some((id.parse().ok()?, word))
}

fn status(jobs: &[Job]) -> String {
    if jobs.is_empty() {
        return "No jobs yet.".to_owned();
    }
    let lines: Vec<String> = jobs
        .iter()
        .map(|job| {
            let request = job.short_request();
            match job.status.as_str() {
                DONE => format!("✓ {request}"),
                FAILED => format!("✗ {request}"),
                ASKING => format!("? {request} (waiting for your answer)"),
                RUNNING => format!("▸ {request} ({} so far)", job.used()),
                _ => format!("… {request} (waiting)"),
            }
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

    use super::{
        Action, CUT, Incoming, Kind, Lasts, action, fit, multipart, read_press, units, with_outcome,
    };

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
    fn a_reply_finds_the_job_it_is_about() {
        let job = |message| {
            serde_json::from_value::<Incoming>(message)
                .expect("a valid message")
                .job()
        };
        let text = |text: &str| job(json!({"message_id": 1, "chat": {"id": 1}, "text": text}));
        assert_eq!(
            text("40% full\n\n[job 12, turns: 2, cost: $0.0100]"),
            Some(12)
        );
        assert_eq!(text("It said [job 3, turns: 1]\n\nand more"), None);
        assert_eq!(text("The site is down.\n\n[watch 3: is it up?]"), None);
        let file = |name: &str| {
            job(json!({
                "message_id": 1, "chat": {"id": 1}, "caption": "The answer is in the file.",
                "document": {"file_name": name, "file_id": "x"},
            }))
        };
        assert_eq!(file("job-7.md"), Some(7));
        assert_eq!(file("suggestion-7.md"), None);
    }

    #[test]
    fn commands_and_messages_without_text() {
        let cases = [
            (Some("/start"), Action::Help),
            (Some("/help"), Action::Help),
            (Some("/status"), Action::Status),
            (Some("/new"), Action::New),
            (Some("/watches"), Action::Watches),
            (Some("/update"), Action::Update),
            (Some("/memory"), Action::Memory),
            (Some("/skills"), Action::Skills),
            (Some("/skill check-disk"), Action::Skill("check-disk")),
            (Some("/watch every 5m x"), Action::Watch("every 5m x")),
            (Some("/watch"), Action::Watch("")),
            (Some("/unwatch 3"), Action::Unwatch("3")),
            (Some("/triggers"), Action::Triggers),
            (Some("/untrigger 3"), Action::Untrigger("3")),
            (Some("/allowed"), Action::Allowed),
            (
                Some("/allow run git --version"),
                Action::Allow("run git --version"),
            ),
            (Some("/disallow 3"), Action::Disallow("3")),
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
    fn texts_are_cut_as_telegram_counts() {
        assert_eq!(fit(&"é".repeat(100), 100), "é".repeat(100));
        assert_eq!(fit(&"🎉".repeat(50), 100), "🎉".repeat(50));
        for text in ["🎉".repeat(51), format!("a{}", "🎉".repeat(50))] {
            let start: String = text.chars().take(9).collect();
            let cut = fit(&text, 100);
            assert!((98..=100).contains(&units(&cut)), "{cut}");
            assert!(cut.starts_with(&start) && cut.ends_with(CUT), "{cut}");
        }
        assert_eq!(with_outcome("a", "b", 100), "a\n\nb");
        let both = with_outcome(&"🎉".repeat(90), "Saved.", 100);
        assert!(
            units(&both) <= 100 && both.ends_with("\n\nSaved."),
            "{both}"
        );
        assert!(units(&with_outcome(&"a".repeat(2000), &"b".repeat(2000), 1024)) <= 1024);
    }

    #[test]
    fn button_data() {
        assert_eq!(read_press("memory 12 yes"), Some((12, Some(Lasts::Always))));
        assert_eq!(read_press("memory 12 once"), Some((12, Some(Lasts::Once))));
        assert_eq!(read_press("memory 12 chat"), Some((12, Some(Lasts::Chat))));
        assert_eq!(read_press("memory 12 no"), Some((12, None)));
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
