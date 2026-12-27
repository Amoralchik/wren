//! Runs the real daemon against a fake Telegram and a fake model, both served
//! from this process: a message goes in, and the report has to come back.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const OWNER: i64 = 42;
const PATIENCE: Duration = Duration::from_secs(30);

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct World {
    /// Offered again to every new daemon, like messages it never confirmed.
    updates: Vec<Value>,
    /// The method and body of each message Telegram accepted.
    sent: Vec<(String, String)>,
    /// The last message ID that Telegram gave out.
    message_id: i64,
    /// How often she said that she is typing.
    typed: usize,
    refused_sends: usize,
    refused_polls: usize,
    model_calls: usize,
    telegram_down: bool,
    /// Telegram understands her, but says no to every message.
    telegram_refuses: bool,
    model_hangs: bool,
    /// The provider wants no more of her, as with a wrong key.
    model_refuses: bool,
    /// Makes an investigation hang once it has this many tool results.
    hangs_after: Option<usize>,
    investigation_calls: usize,
    /// What a check of a watch finds, and how often one ran.
    site: &'static str,
    checks: usize,
    /// Signs of life that reached the monitor.
    pings: usize,
    /// What the provider says a plain question cost.
    cost: Option<f64>,
    /// The file a review wants to change, or the folder of the repositories.
    config: String,
    /// Jobs that a trigger started.
    triggered: usize,
}

struct Fake {
    world: Arc<Mutex<World>>,
    address: String,
}

impl Fake {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = format!("http://{}", listener.local_addr().expect("address"));
        let world = Arc::new(Mutex::new(World::default()));
        let shared = Arc::clone(&world);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let world = Arc::clone(&shared);
                thread::spawn(move || serve(&stream, &world));
            }
        });
        Self { world, address }
    }

    fn message(&self, id: i64, from: i64, text: &str) {
        self.world.lock().expect("lock").updates.push(json!({
            "update_id": id,
            "message": {"message_id": id, "from": {"id": from}, "chat": {"id": from}, "text": text},
        }));
    }

    fn reply(&self, id: i64, text: &str, to: &Value) {
        self.message(id, OWNER, text);
        self.change(|world| {
            let update = world.updates.last_mut().expect("the message");
            update["message"]["reply_to_message"] = to.clone();
        });
    }

    fn change(&self, change: impl FnOnce(&mut World)) {
        change(&mut self.world.lock().expect("lock"));
    }

    fn wait_for(&self, what: &str, ready: impl Fn(&World) -> bool) {
        let deadline = Instant::now() + PATIENCE;
        while !ready(&self.world.lock().expect("lock")) {
            assert!(Instant::now() < deadline, "gave up waiting for {what}");
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn daemon(&self, data_dir: &PathBuf) -> Daemon {
        Daemon(
            Command::new(env!("CARGO_BIN_EXE_wren"))
                .arg("daemon")
                .env("WREN_DATA_DIR", data_dir)
                .env("WREN_API_KEY", "test-key")
                .env("WREN_MODEL", "test-model")
                .env("WREN_API_BASE", &self.address)
                .env("WREN_TELEGRAM_TOKEN", "test-token")
                .env("WREN_TELEGRAM_OWNER_ID", OWNER.to_string())
                .env("WREN_TELEGRAM_API_BASE", &self.address)
                .stderr(Stdio::null())
                .spawn()
                .expect("the daemon should start"),
        )
    }
}

/// Killed on drop, without a chance to clean up: a crash or a hard restart.
struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn serve(mut stream: &TcpStream, world: &Mutex<World>) {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    let _ = reader.read_line(&mut request_line);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().expect("a content length");
        }
    }
    let mut body = vec![0; length];
    if reader.read_exact(&mut body).is_err() {
        return;
    }
    let body = String::from_utf8(body).expect("a text body");

    let path = request_line.split(' ').nth(1).unwrap_or_default();
    let (status, answer) = match path.strip_prefix("/bottest-token/") {
        Some(method) => telegram(method, body, world),
        None if path == "/chat/completions" && world.lock().expect("lock").model_refuses => {
            ("401 Unauthorized", json!({"error": {"message": "no"}}))
        }
        None if path == "/chat/completions" => ("200 OK", model(&body, world)),
        None if path == "/ping/secret" => {
            world.lock().expect("lock").pings += 1;
            ("200 OK", json!({}))
        }
        None => ("404 Not Found", json!({"ok": false})),
    };
    let answer = answer.to_string();
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{answer}",
        answer.len()
    );
}

fn telegram(method: &str, body: String, world: &Mutex<World>) -> (&'static str, Value) {
    if method == "getUpdates" {
        thread::sleep(Duration::from_millis(50));
        {
            let mut world = world.lock().expect("lock");
            if world.telegram_down {
                world.refused_polls += 1;
                return ("502 Bad Gateway", json!({"ok": false}));
            }
        }
        let request: Value = serde_json::from_str(&body).expect("json");
        let offset = request["offset"].as_i64().expect("an offset");
        let updates: Vec<Value> = world
            .lock()
            .expect("lock")
            .updates
            .iter()
            .filter(|update| update["update_id"].as_i64() >= Some(offset))
            .cloned()
            .collect();
        return ("200 OK", json!({"ok": true, "result": updates}));
    }
    let mut world = world.lock().expect("lock");
    if world.telegram_down {
        world.refused_sends += 1;
        return ("502 Bad Gateway", json!({"ok": false}));
    }
    // As the real one does, by its own way of counting.
    let request: Value = serde_json::from_str(&body).unwrap_or_default();
    let too_long = |name: &str, max| {
        let text = request[name].as_str().unwrap_or_default();
        text.encode_utf16().count() > max
    };
    if world.telegram_refuses || too_long("text", 4096) || too_long("caption", 1024) {
        world.refused_sends += 1;
        let error = json!({"ok": false, "description": "Bad Request"});
        return ("400 Bad Request", error);
    }
    if method == "sendChatAction" {
        world.typed += 1;
        return ("200 OK", json!({"ok": true, "result": true}));
    }
    world.sent.push((method.to_owned(), body));
    world.message_id += 1;
    let result = json!({"message_id": 1000 + world.message_id});
    ("200 OK", json!({"ok": true, "result": result}))
}

/// Notes one finding per call, and reports after six of them.
fn investigation(body: &str, world: &Mutex<World>) -> Value {
    let request: Value = serde_json::from_str(body).expect("json");
    let messages = request["messages"].as_array().expect("messages");
    let done = messages.iter().filter(|m| m["role"] == "tool").count();
    world.lock().expect("lock").investigation_calls += 1;
    while world.lock().expect("lock").hangs_after == Some(done) {
        thread::sleep(Duration::from_millis(50));
    }
    let message = if done < 6 && request["tool_choice"] != "none" {
        json!({"role": "assistant", "content": null, "tool_calls": [{
        "id": format!("c{done}"), "type": "function", "function": {
            "name": "note", "arguments": json!({"text": format!("finding {done}")}).to_string(),
        }}]})
    } else {
        json!({"role": "assistant", "content": format!("Report on {done} findings")})
    };
    json!({"choices": [{"message": message}]})
}

/// Compares the site with what the owner was told, as the model should.
fn watch_check(body: &str, world: &Mutex<World>) -> Value {
    let mut world = world.lock().expect("lock");
    world.checks += 1;
    // This one looks at a file first, and tells what it says.
    if let Some((_, path)) = body.split_once("does this file say up: ") {
        let request: Value = serde_json::from_str(body).expect("json");
        let last = request["messages"].as_array().and_then(|all| all.last());
        let last = last.expect("a message");
        let message = if last["role"] == "tool" {
            let up = last["content"].as_str().is_some_and(|text| text == "up");
            let answer = match (up, body.contains("last told:\\nThe file says up")) {
                (true, true) => "SAME",
                (true, false) => "CHANGED OK\nThe file says up",
                (false, _) => "CHANGED PROBLEM\nThe file says down",
            };
            json!({"role": "assistant", "content": answer})
        } else {
            let path = path.split("\\n").next().expect("a path");
            json!({"role": "assistant", "content": null, "tool_calls": [{
                "id": "c1", "type": "function",
                "function": {"name": "read_file", "arguments": json!({"path": path}).to_string()},
            }]})
        };
        return json!({"choices": [{"message": message}]});
    }
    let answer = if body.contains(&format!("last told:\\n{}", world.site)) {
        "SAME".to_owned()
    } else {
        format!("CHANGED\n{}", world.site)
    };
    json!({"choices": [{"message": {"role": "assistant", "content": answer}}]})
}

/// Only a job about remembering teaches anything here.
fn reflection(body: &str) -> Value {
    let answer = if body.contains("The skill check-backups that Wren used") {
        // The second run gets here with the text it followed.
        assert!(body.contains("1. Read backups.txt"), "{body}");
        "user.md\n+ Has used the skill"
    } else if body.contains("check the backups") {
        assert!(
            body.contains("read_file {"),
            "what she ran is missing: {body}"
        );
        "SKILL check-backups\nWhen: the owner asks to check the backups\n1. Read backups.txt\nEND"
    } else if body.contains("plan the party") {
        let steps = "🎉".repeat(2500);
        let answer = format!("SKILL plan-party\nWhen: the owner plans a party\n1. {steps}\nEND");
        return json!({"choices": [{"message": {"role": "assistant", "content": answer}}]});
    } else if body.contains("please remember") {
        "user.md\n+ Lives in Springfield"
    } else {
        "NONE"
    };
    json!({"choices": [{"message": {"role": "assistant", "content": answer}}]})
}

/// Follows the skill when there is one, as the model should, and otherwise
/// finds its own way.
fn backup_check(body: &str) -> Value {
    let request: Value = serde_json::from_str(body).expect("json");
    let system = request["messages"][0]["content"].as_str().expect("text");
    let last = request["messages"].as_array().and_then(|all| all.last());
    let last = last.expect("a message");
    let message = if last["role"] == "tool" {
        let loaded = last["content"]
            .as_str()
            .is_some_and(|text| text.contains("1. Read backups.txt"));
        json!({"role": "assistant", "content": format!("followed the skill: {loaded}")})
    } else {
        let (name, arguments) =
            if system.contains("- check-backups: the owner asks to check the backups") {
                ("use_skill", json!({"name": "check-backups"}))
            } else {
                ("read_file", json!({"path": "backups.txt"}))
            };
        json!({"role": "assistant", "content": null, "tool_calls": [{
            "id": "c1", "type": "function",
            "function": {"name": name, "arguments": arguments.to_string()},
        }]})
    };
    json!({"choices": [{"message": message}]})
}

/// Suggests one change, and then reports.
fn review(body: &str, world: &Mutex<World>) -> Value {
    let request: Value = serde_json::from_str(body).expect("json");
    let messages = request["messages"].as_array().expect("messages");
    let last = messages.last().expect("a message");
    let message = if last["role"] == "tool" {
        json!({"role": "assistant", "content": format!("Review: {}", last["content"])})
    } else {
        let journal = "how full is the disk? -> 40% full";
        assert!(body.contains(journal), "no journal: {body}");
        let arguments = json!({
            "path": world.lock().expect("lock").config,
            "old_text": "rotate 52",
            "new_text": "rotate 4",
            "why": "Old logs fill the disk.",
        });
        json!({"role": "assistant", "content": null, "tool_calls": [{
            "id": "c1", "type": "function",
            "function": {"name": "propose_change", "arguments": arguments.to_string()},
        }]})
    };
    json!({"choices": [{"message": message}]})
}

/// Suggests the trigger, and later does its task: gets the new commits, and
/// writes about them if the last one is a merge.
fn release_note(body: &str, world: &Mutex<World>) -> Value {
    let request: Value = serde_json::from_str(body).expect("json");
    let messages = request["messages"].as_array().expect("messages");
    let results: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
    let started = body.contains("This job was started by a trigger");
    let may_suggest = request["tools"].to_string().contains("propose_trigger");
    assert_eq!(may_suggest, !started, "{body}");

    let mut world = world.lock().expect("lock");
    let git = world.config.clone();
    let call = |name: &str, arguments: Value| {
        json!({"role": "assistant", "content": null, "tool_calls": [{
            "id": format!("c{}", results.len()), "type": "function",
            "function": {"name": name, "arguments": arguments.to_string()},
        }]})
    };
    let says = |text: &str| json!({"role": "assistant", "content": text});
    let message = match (started, results.as_slice()) {
        (false, []) => call(
            "propose_trigger",
            json!({
                "command": format!("git ls-remote {git}/origin.git refs/heads/main"),
                "task": "Write a release note for each new merge",
                "why": "You get a note after each merge.",
            }),
        ),
        (false, _) => says("I suggested it."),
        (true, []) => {
            world.triggered += 1;
            call(
                "shell",
                json!({"command": format!("git -C {git}/mirror.git fetch")}),
            )
        }
        (true, [_]) => call(
            "shell",
            json!({"command": format!("git -C {git}/mirror.git log main --first-parent -n 20 --stat")}),
        ),
        (true, [.., log]) => {
            let log = log["content"].as_str().expect("text");
            let last = log.split("commit ").nth(1).expect("a commit");
            let hash = last.lines().next().expect("a hash");
            let event = messages[1]["content"].as_str().expect("text");
            let now = event.split("returns now:").nth(1).expect("the output");
            assert!(now.contains(hash), "{event}\n{log}");
            match last.split("Merge: ").nth(1) {
                Some(merge) => {
                    let title = merge.lines().find(|line| line.starts_with("    "));
                    says(&format!("Release note: {}", title.expect("a title").trim()))
                }
                None => says("NOTHING"),
            }
        }
    };
    json!({"choices": [{"message": message}]})
}

/// Tries the command, and asks for it when it is refused.
fn version_check(body: &str) -> Value {
    let request: Value = serde_json::from_str(body).expect("json");
    let last = request["messages"].as_array().and_then(|all| all.last());
    let last = last.expect("a message");
    let call = |name: &str, arguments: Value| {
        json!({"role": "assistant", "content": null, "tool_calls": [{
            "id": "c1", "type": "function",
            "function": {"name": name, "arguments": arguments.to_string()},
        }]})
    };
    let message = match last["content"].as_str().filter(|_| last["role"] == "tool") {
        // She hands on the line that the refusal came with.
        None if last["content"]
            .as_str()
            .is_some_and(|asked| asked.starts_with("how can I")) =>
        {
            let earlier = request["messages"].to_string();
            let line = earlier.split("in the chat:\\n").last().expect("a line");
            let line = line.split(['"', '\\']).next().expect("a line");
            json!({"role": "assistant", "content": format!("Send me this:\n```\n{line}\n```")})
        }
        None => call("shell", json!({"command": "git --version"})),
        Some(result) if body.contains("only try it") => {
            json!({"role": "assistant", "content": format!("I got: {result}")})
        }
        Some(result) if result.contains("The owner allowed it") => {
            call("shell", json!({"command": "git --version"}))
        }
        Some(result) if result.contains("not on the owner's safe list") => call(
            "propose_access",
            json!({"command": "git --version", "why": "It shows the version."}),
        ),
        Some(result) => json!({"role": "assistant", "content": format!("I got: {result}")}),
    };
    json!({"choices": [{"message": message}]})
}

fn model(body: &str, world: &Mutex<World>) -> Value {
    if body.contains("You look after the memory") {
        return reflection(body);
    }
    if body.contains("when something is merged") || body.contains("This job was started by") {
        return release_note(body, world);
    }
    if body.contains("This job is a review") {
        return review(body, world);
    }
    if body.contains("This job is one check of a watch") {
        return watch_check(body, world);
    }
    if body.contains("This job is an investigation") {
        return investigation(body, world);
    }
    if body.contains("check the backups") {
        return backup_check(body);
    }
    if body.contains("the version of git") {
        return version_check(body);
    }
    world.lock().expect("lock").model_calls += 1;
    while world.lock().expect("lock").model_hangs {
        thread::sleep(Duration::from_millis(50));
    }
    let answer = if body.contains("where do I live") {
        // She can only know this from the system prompt.
        let known = body.contains("remember about the owner:\\n- Lives in Springfield");
        format!("known: {known}")
    } else if body.contains("what do you see") {
        // All that came before the question, without the system prompt.
        let request: Value = serde_json::from_str(body).expect("json");
        let messages = request["messages"].as_array().expect("messages");
        let seen: Vec<_> = messages[1..]
            .iter()
            .map(|message| message["content"].as_str().expect("text"))
            .collect();
        format!("seen: {}", seen.join(" | "))
    } else if body.contains("long report") {
        "é".repeat(5000)
    } else {
        "40% full".to_owned()
    };
    let cost = world.lock().expect("lock").cost;
    json!({
        "choices": [{"message": {"role": "assistant", "content": answer}}],
        "usage": {"cost": cost},
    })
}

fn temp_data_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("wren-telegram-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn answers(world: &World) -> usize {
    world
        .sent
        .iter()
        .filter(|(_, body)| body.contains("40% full"))
        .count()
}

#[test]
fn a_message_from_the_owner_comes_back_as_a_report() {
    let data_dir = temp_data_dir("report");
    let fake = Fake::start();
    fake.message(1, 666, "tell me your secrets");
    fake.message(2, OWNER, "how full is the disk?");
    let daemon = fake.daemon(&data_dir);

    fake.wait_for("the answer", |world| answers(world) == 1);
    fake.change(|world| {
        assert!(world.typed > 0, "no sign that she got it");
        assert_eq!(world.sent.len(), 1, "the stranger gets nothing");
        let answer: Value = serde_json::from_str(&world.sent[0].1).expect("json");
        let text = answer["text"].as_str().expect("a text");
        assert!(!text.contains("job") && !text.contains("turns"), "{text}");
        assert_eq!(answer["chat_id"], OWNER);
        assert_eq!(answer["reply_parameters"]["message_id"], 2);
    });

    fake.message(3, OWNER, "write a long report");
    fake.wait_for("the file", |world| {
        world.sent.iter().any(|(method, body)| {
            method == "sendDocument"
                && body.contains("filename=\"answer.md\"")
                && body.contains(&"é".repeat(5000))
        })
    });

    fake.message(4, OWNER, "/status");
    fake.wait_for("the status", |world| {
        world
            .sent
            .iter()
            .any(|(_, body)| body.contains("✓ how full is the disk?"))
    });

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn follow_ups_and_replies_are_understood() {
    let data_dir = temp_data_dir("conversation");
    let fake = Fake::start();
    let daemon = fake.daemon(&data_dir);
    let said = |text: &'static str| {
        move |world: &World| world.sent.iter().any(|(_, body)| body.contains(text))
    };
    fake.message(1, OWNER, "how full is the disk?");
    fake.wait_for("the answer", |world| answers(world) == 1);
    fake.message(2, OWNER, "what do you see?");
    fake.wait_for(
        "the follow-up",
        said("seen: how full is the disk? | 40% full | what do you see?"),
    );

    fake.message(3, OWNER, "/new");
    fake.message(4, OWNER, "now what do you see?");
    fake.wait_for("a fresh start", said("seen: now what do you see?"));

    // To an alert, which is no question of the owner.
    let alert = json!({
        "message_id": 90, "from": {"id": 1}, "chat": {"id": OWNER},
        "text": "The site is down.",
    });
    fake.message(5, OWNER, "/new");
    fake.reply(6, "so what do you see?", &alert);
    fake.wait_for(
        "the quote",
        said("seen: I reply to this message:\\n&gt; The site is down.\\n\\nso what do you see?"),
    );

    // To the file with the first answer, which goes back to its conversation.
    let file = json!({
        "message_id": 91, "from": {"id": 1}, "chat": {"id": OWNER},
        "caption": "in the file", "document": {"file_name": "job-1.md", "file_id": "x"},
    });
    fake.reply(7, "and here, what do you see?", &file);
    fake.wait_for("the old conversation", |world| {
        world.sent.iter().any(|(_, body)| {
            body.contains("seen: how full is the disk? | 40% full | what do you see?")
                && body.contains("&gt; 40% full\\n\\nand here, what do you see?")
        })
    });

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

/// The last message of this kind with this text.
fn last_sent(world: &World, method: &str, text: &str) -> Option<Value> {
    let found = |(sent, body): &&(String, String)| sent == method && body.contains(text);
    let (_, body) = world.sent.iter().rev().find(found)?;
    serde_json::from_str(body).ok()
}

#[test]
fn the_owner_can_watch_her_work_and_keeps_only_the_answer() {
    let data_dir = temp_data_dir("live");
    let fake = Fake::start();
    fake.change(|world| world.hangs_after = Some(2));
    fake.message(1, OWNER, "/investigate why the server is slow");
    let daemon = fake.daemon(&data_dir);

    fake.wait_for("the progress", |world| {
        last_sent(world, "sendMessage", "Thinking").is_some()
    });
    let mut shown = 0;
    fake.change(|world| {
        shown = 1000 + world.message_id;
        let progress = last_sent(world, "sendMessage", "Thinking").expect("sent");
        assert_eq!(progress["reply_parameters"]["message_id"], 1);
        assert_eq!(progress["disable_notification"], true);
        let text = progress["text"].as_str().expect("a text");
        assert_eq!(text.matches("✓ Writing down what I found").count(), 2);
        assert!(world.typed > 0);
        world.hangs_after = Some(4);
    });
    fake.wait_for("more progress", |world| {
        last_sent(world, "editMessageText", "✓").is_some_and(|edit| {
            let text = edit["text"].as_str().unwrap_or_default();
            edit["message_id"] == shown && text.matches('✓').count() == 4
        })
    });
    // Another question of the same kind has to wait, and she says so.
    fake.message(2, OWNER, "/investigate something else");
    fake.wait_for("what comes next", |world| {
        last_sent(world, "sendMessage", "This is next").is_some()
    });
    fake.change(|world| world.hangs_after = None);
    fake.wait_for("the tidying up", |world| {
        last_sent(world, "deleteMessage", &shown.to_string()).is_some()
    });
    fake.change(|world| {
        let place = |method: &str, text: &str| {
            let found = |(sent, body): &(String, String)| sent == method && body.contains(text);
            world.sent.iter().position(found).expect("sent")
        };
        let answer = place("sendMessage", "Report on 6 findings");
        assert!(
            answer < place("deleteMessage", &shown.to_string()),
            "the answer comes first"
        );
    });

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn a_failed_question_can_be_tried_again_and_replied_to() {
    let data_dir = temp_data_dir("again");
    let fake = Fake::start();
    fake.change(|world| world.model_refuses = true);
    fake.message(1, OWNER, "how full is the disk?");
    let daemon = fake.daemon(&data_dir);
    fake.wait_for("the failure", |world| {
        last_sent(world, "sendMessage", "That did not work").is_some()
    });
    fake.change(|world| {
        world.model_refuses = false;
        let failure = last_sent(world, "sendMessage", "That did not work").expect("sent");
        let button = &failure["reply_markup"]["inline_keyboard"][0][0];
        assert_eq!(button["text"], "Try again");
        // Pressed twice, and by a stranger first.
        for (update, from) in [(2, 666), (3, OWNER), (4, OWNER)] {
            world
                .updates
                .push(json!({"update_id": update, "callback_query": {
                    "id": update.to_string(), "from": {"id": from}, "data": button["callback_data"],
                    "message": {"message_id": 1001, "chat": {"id": OWNER}, "text": "?"},
                }}));
        }
    });
    fake.wait_for("the answer", |world| answers(world) == 1);
    let mut answered = 0;
    fake.wait_for("both presses", |world| {
        let press = |(method, _): &&(String, String)| method == "answerCallbackQuery";
        world.sent.iter().filter(press).count() == 2
    });
    fake.change(|world| {
        assert_eq!(world.model_calls, 1);
        // Every message counts, so its place tells its ID.
        let place = world
            .sent
            .iter()
            .position(|(_, body)| body.contains("40% full"));
        answered = 1001 + i64::try_from(place.expect("sent")).expect("small");
    });

    // A reply finds its conversation, although nothing in the text says so.
    fake.message(5, OWNER, "/new");
    let answer = json!({
        "message_id": answered, "chat": {"id": OWNER}, "text": "40% full\n\n1 s",
    });
    thread::sleep(Duration::from_millis(500));
    fake.reply(6, "what do you see?", &answer);
    fake.wait_for("the old conversation", |world| {
        last_sent(world, "sendMessage", "seen: how full is the disk?").is_some()
    });

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn restarts_and_outages_neither_lose_nor_repeat_a_report() {
    let data_dir = temp_data_dir("restart");
    let fake = Fake::start();
    fake.change(|world| world.model_hangs = true);
    fake.message(1, OWNER, "how full is the disk?");

    // Killed in the middle of the job.
    let first = fake.daemon(&data_dir);
    fake.wait_for("the job to start", |world| world.model_calls == 1);
    drop(first);

    // Finishes the job, but Telegram is down, and then it is killed too.
    fake.change(|world| {
        world.sent.clear();
        world.model_hangs = false;
        world.telegram_down = true;
    });
    let second = fake.daemon(&data_dir);
    fake.wait_for("a refused report", |world| world.refused_sends > 0);
    drop(second);

    fake.change(|world| world.telegram_down = false);
    let third = fake.daemon(&data_dir);
    fake.wait_for("the answer", |world| answers(world) == 1);
    // Long enough for a second delivery or a repeated job to show up.
    thread::sleep(Duration::from_secs(3));
    fake.change(|world| {
        assert_eq!(world.sent.len(), 1, "{:?}", world.sent);
        assert_eq!(world.model_calls, 2);
    });

    drop(third);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn an_investigation_survives_a_restart_and_delivers_its_report() {
    let data_dir = temp_data_dir("investigate");
    let fake = Fake::start();
    fake.change(|world| world.hangs_after = Some(3));
    fake.message(1, OWNER, "/investigate why the server is slow");

    let first = fake.daemon(&data_dir);
    fake.wait_for("the fourth step", |world| world.investigation_calls == 4);
    // A quick question does not wait for the investigation.
    fake.message(2, OWNER, "how full is the disk?");
    fake.wait_for("the quick answer", |world| answers(world) == 1);
    fake.message(3, OWNER, "/status");
    fake.wait_for("the status", |world| {
        let running = "▸ [investigate] why the server is slow (";
        world.sent.iter().any(|(_, body)| body.contains(running))
    });
    drop(first);

    fake.change(|world| {
        world.sent.clear();
        world.hangs_after = None;
    });
    let second = fake.daemon(&data_dir);
    fake.wait_for("the report", |world| {
        let report = |(_, body): &(String, String)| body.contains("Report on 6 findings");
        world.sent.iter().any(report)
    });
    // Four calls before the restart. Only the one cut off is made again.
    fake.change(|world| assert_eq!(world.investigation_calls, 4 + 4));

    let job = data_dir.join("jobs").join("1");
    let notes = std::fs::read_to_string(job.join("notes.md")).expect("notes");
    let expected: Vec<String> = (0..6).map(|n| format!("- finding {n}")).collect();
    assert_eq!(notes.lines().collect::<Vec<_>>(), expected);
    let report = std::fs::read_to_string(job.join("report.md")).expect("report");
    assert!(report.contains("> why the server is slow"), "{report}");
    assert!(report.contains("Report on 6 findings"), "{report}");
    assert!(!job.join("progress.json").exists());

    drop(second);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn a_watch_runs_five_times_and_messages_only_on_the_one_change() {
    let data_dir = temp_data_dir("watch");
    let fake = Fake::start();
    fake.change(|world| world.site = "The site is up.");
    fake.message(1, OWNER, "/watch every 1h is the site up?");
    let daemon = fake.daemon(&data_dir);
    fake.wait_for("how it is now", |world| {
        let first = |(_, body): &(String, String)| body.contains("This is how it is");
        world.sent.iter().any(first)
    });
    fake.change(|world| {
        assert!(world.sent[0].1.contains("Watch 1 added"));
        assert_eq!(world.sent.len(), 2);
        world.sent.clear();
        world.checks = 0;
    });

    let database = rusqlite::Connection::open(data_dir.join("wren.db")).expect("database");
    database.busy_timeout(PATIENCE).expect("timeout");
    for run in 1..=5 {
        if run == 3 {
            fake.change(|world| world.site = "The site is down.");
        }
        // Makes the scheduler believe an hour went by.
        database
            .execute(
                "UPDATE watches SET checked_minute = checked_minute - 60",
                [],
            )
            .expect("update");
        fake.wait_for("the check", |world| world.checks == run);
        let deadline = Instant::now() + PATIENCE;
        let busy = "SELECT count(*) FROM jobs WHERE status IN ('queued', 'running')";
        while database
            .query_row(busy, [], |row| row.get::<_, u32>(0))
            .expect("count")
            > 0
        {
            assert!(Instant::now() < deadline, "the check did not finish");
            thread::sleep(Duration::from_millis(50));
        }
    }
    fake.wait_for("the news", |world| !world.sent.is_empty());
    // Long enough for a message that should not be there.
    thread::sleep(Duration::from_secs(2));
    fake.change(|world| {
        assert_eq!(world.checks, 5);
        assert_eq!(world.sent.len(), 1, "{:?}", world.sent);
        assert!(world.sent[0].1.contains("The site is down."));
        world.sent.clear();
    });

    fake.message(2, OWNER, "/watches");
    fake.message(3, OWNER, "/unwatch 1");
    fake.wait_for("both answers", |world| world.sent.len() == 2);
    fake.change(|world| {
        assert!(world.sent[0].1.contains("1. is the site up? (every 1h)"));
        assert!(world.sent[1].1.contains("Watch 1 removed."));
    });

    drop(daemon);
    drop(database);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn an_unchanged_check_does_not_ask_the_model_but_the_first_of_a_day_does() {
    let data_dir = temp_data_dir("unchanged");
    let site = data_dir.join("site");
    std::fs::create_dir_all(&site).expect("create");
    let file = site.join("status");
    std::fs::write(&file, "up").expect("write");
    std::fs::write(
        data_dir.join("safe-folders.txt"),
        site.display().to_string(),
    )
    .expect("write");
    let fake = Fake::start();
    // Forward slashes, so the path needs no escaping.
    let path = file.display().to_string().replace('\\', "/");
    fake.message(
        1,
        OWNER,
        &format!("/watch every 1h does this file say up: {path}"),
    );
    let daemon = fake.daemon(&data_dir);
    fake.wait_for("how it is now", |world| {
        let first = |(_, body): &(String, String)| body.contains("This is how it is");
        world.sent.iter().any(first)
    });
    fake.change(|world| world.sent.clear());

    let database = rusqlite::Connection::open(data_dir.join("wren.db")).expect("database");
    database.busy_timeout(PATIENCE).expect("timeout");
    let done = || {
        let count = "SELECT count(*) FROM jobs WHERE status = 'done'";
        database
            .query_row(count, [], |row| row.get::<_, u32>(0))
            .expect("count")
    };
    // Runs one check, and returns how many model calls it took.
    let check = |also: &str| {
        fake.change(|world| world.checks = 0);
        let before = done();
        database
            .execute_batch(&format!(
                "UPDATE watches SET checked_minute = checked_minute - 60{also}"
            ))
            .expect("update");
        let deadline = Instant::now() + PATIENCE;
        while done() == before {
            assert!(Instant::now() < deadline, "the check did not finish");
            thread::sleep(Duration::from_millis(50));
        }
        fake.world.lock().expect("lock").checks
    };
    let said = |text: &'static str| {
        move |world: &World| world.sent.iter().any(|(_, body)| body.contains(text))
    };

    for _ in 0..3 {
        assert_eq!(check(""), 0, "asked although nothing changed");
    }
    let yesterday = ", looked_day = date(looked_day, '-1 day')";
    assert_eq!(check(yesterday), 2, "a new day is judged again");
    assert_eq!(check(""), 0);
    fake.change(|world| assert!(world.sent.is_empty(), "{:?}", world.sent));

    std::fs::write(&file, "down").expect("write");
    assert_eq!(check(""), 2, "missed the change");
    fake.wait_for("the problem", said("The file says down"));
    // A reminder needs no model either.
    let day_later = ", problem_since = problem_since - 86400, reminded_at = reminded_at - 86400";
    assert_eq!(check(day_later), 0);
    fake.wait_for("the reminder", said("Still a problem after 1 day"));
    std::fs::write(&file, "up").expect("write");
    assert_eq!(check(""), 2);
    fake.wait_for("the recovery", said("Recovered after 1 day"));
    fake.change(|world| assert_eq!(world.sent.len(), 3, "{:?}", world.sent));

    drop(daemon);
    drop(database);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn an_approved_fact_is_used_in_the_next_job() {
    let data_dir = temp_data_dir("memory");
    let fake = Fake::start();
    fake.message(1, OWNER, "where do I live?");
    let daemon = fake.daemon(&data_dir);
    let said = |text: &'static str| {
        move |world: &World| world.sent.iter().any(|(_, body)| body.contains(text))
    };
    fake.wait_for("no idea", said("known: false"));

    fake.message(2, OWNER, "please remember that I live in Springfield");
    fake.wait_for("the suggestion", said("+ Lives in Springfield"));
    let file = data_dir.join("memory").join("user.md");
    fake.change(|world| {
        let (_, body) = world.sent.last().expect("a suggestion");
        let body: Value = serde_json::from_str(body).expect("json");
        let buttons = &body["reply_markup"]["inline_keyboard"][0];
        assert_eq!(buttons[0]["callback_data"], "memory 1 yes");
        assert_eq!(buttons[1]["callback_data"], "memory 1 no");
        // A stranger's press comes first and must do nothing.
        for (update, from, verdict) in [(3, 666, "no"), (4, OWNER, "yes")] {
            world.updates.push(json!({
                "update_id": update,
                "callback_query": {
                    "id": update.to_string(), "from": {"id": from},
                    "data": format!("memory 1 {verdict}"),
                    "message": {"message_id": 77, "chat": {"id": OWNER}, "text": body["text"]},
                },
            }));
        }
    });
    fake.wait_for("the confirmation", said("Saved. I will use it"));
    fake.change(|world| {
        let methods: Vec<_> = world.sent.iter().map(|(method, _)| method).collect();
        let count = |name: &str| methods.iter().filter(|method| **method == name).count();
        assert_eq!(count("answerCallbackQuery"), 1);
        assert_eq!(count("editMessageText"), 1);
    });
    let saved = std::fs::read_to_string(file).expect("the file");
    assert_eq!(saved, "- Lives in Springfield\n");

    fake.message(5, OWNER, "where do I live?");
    fake.wait_for("the fact", said("known: true"));

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn the_second_run_of_a_task_uses_the_saved_skill() {
    let data_dir = temp_data_dir("skill");
    let fake = Fake::start();
    let daemon = fake.daemon(&data_dir);
    let said = |text: &'static str| {
        move |world: &World| world.sent.iter().any(|(_, body)| body.contains(text))
    };

    fake.message(1, OWNER, "check the backups");
    fake.wait_for("the first run", said("followed the skill: false"));
    fake.wait_for(
        "the suggestion",
        said("save these steps as the skill check-backups?"),
    );
    let file = data_dir
        .join("skills")
        .join("check-backups")
        .join("SKILL.md");
    assert!(!file.exists(), "saved without the owner's word");

    fake.change(|world| {
        world.updates.push(json!({
            "update_id": 2,
            "callback_query": {
                "id": "2", "from": {"id": OWNER}, "data": "memory 1 yes",
                "message": {"message_id": 77, "chat": {"id": OWNER}, "text": "?"},
            },
        }));
    });
    fake.wait_for("the confirmation", said("Saved. I will use it"));
    assert!(file.exists());

    fake.message(3, OWNER, "check the backups");
    fake.wait_for("the second run", said("followed the skill: true"));
    fake.wait_for("looking back on it", said("+ Has used the skill"));

    fake.message(4, OWNER, "/skill check-backups");
    fake.wait_for(
        "the skill's text",
        said("When: the owner asks to check the backups"),
    );

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn an_approved_improvement_is_applied_and_logged_with_its_diff() {
    let data_dir = temp_data_dir("review");
    let server = temp_data_dir("review-server");
    std::fs::create_dir_all(&server).expect("create");
    let config = server.join("logrotate.conf");
    std::fs::write(&config, "weekly\nrotate 52\n").expect("write");
    let fake = Fake::start();
    fake.change(|world| world.config = config.to_str().expect("a plain path").to_owned());
    let daemon = fake.daemon(&data_dir);
    let said = |text: &'static str| {
        move |world: &World| world.sent.iter().any(|(_, body)| body.contains(text))
    };

    fake.message(1, OWNER, "how full is the disk?");
    fake.wait_for("the answer", said("40% full"));
    // The journal is written just after the answer.
    let journal = data_dir.join("memory").join("journal");
    fake.wait_for("the journal", |_| journal.exists());
    thread::sleep(Duration::from_millis(200));

    fake.message(2, OWNER, "/review");
    fake.wait_for("the diff", said("- rotate 52\\n+ rotate 4"));
    fake.wait_for("the report", said("sent to the owner, who decides"));
    let press = |update: i64, from: i64| {
        json!({
            "update_id": update,
            "callback_query": {
                "id": update.to_string(), "from": {"id": from}, "data": "memory 1 yes",
                "message": {"message_id": 77, "chat": {"id": OWNER}, "text": "?"},
            },
        })
    };
    fake.change(|world| world.updates.push(press(3, 666)));
    // Answered after the stranger's press, so that one was dealt with.
    fake.message(4, OWNER, "/help");
    fake.wait_for("the help", said("/unwatch"));
    let read = || std::fs::read_to_string(&config).expect("read");
    assert_eq!(read(), "weekly\nrotate 52\n", "changed without the owner");

    fake.change(|world| world.updates.push(press(5, OWNER)));
    fake.wait_for("the confirmation", said("Applied, and logged"));
    assert_eq!(read(), "weekly\nrotate 4\n");
    let log = std::fs::read_to_string(data_dir.join("changes").join("log.md")).expect("the log");
    assert!(log.contains("- rotate 52\n+ rotate 4"), "{log}");

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
    std::fs::remove_dir_all(&server).expect("clean up");
}

/// A repository to merge in, and her own copy of it.
struct Repositories(PathBuf);

impl Repositories {
    fn new() -> Self {
        let folder = temp_data_dir("trigger-server");
        std::fs::create_dir_all(&folder).expect("create");
        let new = Self(folder);
        new.git("init --quiet --bare --initial-branch=main origin.git");
        new.git("init --quiet --initial-branch=main work");
        new.push("first");
        new.git("clone --quiet --mirror origin.git mirror.git");
        new
    }

    fn git(&self, arguments: &str) {
        let done = Command::new("git")
            .current_dir(&self.0)
            .args(["-c", "user.name=Test", "-c", "user.email=test@localhost"])
            .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
            .args(arguments.split(' '))
            .output()
            .expect("git runs");
        assert!(done.status.success(), "git {arguments}: {done:?}");
    }

    fn push(&self, title: &str) {
        self.git(&format!("-C work commit --quiet --allow-empty -m {title}"));
        self.git("-C work push --quiet ../origin.git main");
    }

    fn merge(&self, title: &str) {
        self.git("-C work checkout --quiet -b change");
        self.git("-C work commit --quiet --allow-empty -m work");
        self.git("-C work checkout --quiet main");
        self.git(&format!("-C work merge --quiet --no-ff -m {title} change"));
        self.git("-C work branch --quiet -d change");
        self.git("-C work push --quiet ../origin.git main");
    }

    /// With forward slashes, so the path needs no escaping.
    fn path(&self) -> String {
        self.0.display().to_string().replace('\\', "/")
    }

    fn safe_list(&self) -> String {
        let folder = self.path();
        format!(
            "=git ls-remote {folder}/origin.git refs/heads/main\n\
             =git -C {folder}/mirror.git fetch\n\
             =git -C {folder}/mirror.git log main --first-parent -n 20 --stat\n"
        )
    }
}

fn wait_for_row(database: &rusqlite::Connection, what: &str, table_and_condition: &str) {
    let sql = format!("SELECT EXISTS (SELECT 1 FROM {table_and_condition})");
    let deadline = Instant::now() + PATIENCE;
    while !database
        .query_row(&sql, [], |row| row.get::<_, bool>(0))
        .expect("query")
    {
        assert!(Instant::now() < deadline, "gave up waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

/// Makes her believe that a minute went by, and waits for the check.
fn check_triggers(database: &rusqlite::Connection) {
    database
        .execute("UPDATE triggers SET checked_at = 0", [])
        .expect("update");
    wait_for_row(database, "the check", "triggers WHERE checked_at > 0");
}

#[test]
fn each_merge_brings_one_release_note() {
    let data_dir = temp_data_dir("trigger");
    std::fs::create_dir_all(&data_dir).expect("create");
    let server = Repositories::new();
    std::fs::write(data_dir.join("safe-commands.txt"), server.safe_list()).expect("write");

    let fake = Fake::start();
    fake.change(|world| world.config = server.path());
    let daemon = fake.daemon(&data_dir);
    fake.message(1, OWNER, "when something is merged, write a release note");
    fake.wait_for("the suggestion", |world| {
        let asks = |(_, body): &(String, String)| body.contains("Shall I set up this trigger?");
        world.sent.iter().any(asks)
    });
    let database = rusqlite::Connection::open(data_dir.join("wren.db")).expect("database");
    database.busy_timeout(PATIENCE).expect("timeout");
    let notes = |world: &World| {
        let note = |(_, body): &&(String, String)| body.contains("Release note: ");
        world.sent.iter().filter(note).count()
    };

    server.merge("Before-the-approval");
    fake.change(|world| {
        world.updates.push(json!({
            "update_id": 2,
            "callback_query": {
                "id": "2", "from": {"id": OWNER}, "data": "memory 1 yes",
                "message": {"message_id": 77, "chat": {"id": OWNER}, "text": "?"},
            },
        }));
    });
    wait_for_row(&database, "the start", "triggers WHERE seen IS NOT NULL");
    for _ in 0..3 {
        check_triggers(&database);
    }
    fake.change(|world| assert_eq!(world.triggered, 0, "nothing happened"));

    server.merge("Add-dark-mode");
    check_triggers(&database);
    fake.wait_for("the note", |world| notes(world) == 1);
    fake.change(|world| {
        let (_, body) = world.sent.last().expect("the note");
        assert!(body.contains("Release note: Add-dark-mode"), "{body}");
        assert!(body.contains("Trigger 1: Write a release note"), "{body}");
    });
    check_triggers(&database);

    // A push without a merge is dealt with in silence.
    server.push("direct");
    check_triggers(&database);
    wait_for_row(
        &database,
        "the silent job",
        "jobs WHERE silent = 1 AND status = 'done'",
    );

    // What happens while she is down is found afterwards.
    drop(daemon);
    server.merge("Fix-the-login");
    database
        .execute("UPDATE triggers SET checked_at = 0", [])
        .expect("update");
    let daemon = fake.daemon(&data_dir);
    fake.wait_for("the second note", |world| notes(world) == 2);
    check_triggers(&database);
    fake.change(|world| {
        assert_eq!(world.triggered, 3);
        let (_, body) = world.sent.last().expect("the note");
        assert!(body.contains("Release note: Fix-the-login"), "{body}");
        world.sent.clear();
    });

    // The updates from before are sent again to a new daemon, and do nothing.
    fake.message(3, OWNER, "/triggers");
    fake.message(4, OWNER, "/untrigger 1");
    fake.wait_for("the end", |world| {
        let removed = |(_, body): &(String, String)| body.contains("Trigger 1 removed.");
        world.sent.iter().any(removed)
    });

    drop(daemon);
    drop(database);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
    std::fs::remove_dir_all(&server.0).expect("clean up");
}

#[test]
fn a_command_can_be_allowed_from_the_chat() {
    let data_dir = temp_data_dir("access");
    let fake = Fake::start();
    let daemon = fake.daemon(&data_dir);
    let said = |text: &'static str| {
        move |world: &World| world.sent.iter().any(|(_, body)| body.contains(text))
    };
    fake.message(1, OWNER, "can you check the version of git?");
    fake.wait_for(
        "the request",
        said("Shall I be allowed to run this command?"),
    );
    fake.change(|world| {
        assert!(!said("git version")(world), "it ran without approval");
        world.updates.push(json!({
            "update_id": 2,
            "callback_query": {
                "id": "2", "from": {"id": OWNER}, "data": "memory 1 yes",
                "message": {"message_id": 77, "chat": {"id": OWNER}, "text": "?"},
            },
        }));
    });
    fake.wait_for("the approval", said("/disallow 1 takes this back"));
    // Without being asked again.
    fake.wait_for("the version", said("git version"));
    fake.message(4, OWNER, "/allowed");
    fake.wait_for("the list", said("1. command: git --version"));
    fake.message(5, OWNER, "/disallow 1");
    fake.wait_for("the end", said("1 is no longer allowed."));

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

/// She waits for the owner's answer without holding up anything else, also
/// over a restart and after a new conversation began.
#[test]
fn a_question_waits_for_permission_and_goes_on_by_itself() {
    let data_dir = temp_data_dir("waits");
    let fake = Fake::start();
    let daemon = fake.daemon(&data_dir);
    let said = |text: &'static str| {
        move |world: &World| world.sent.iter().any(|(_, body)| body.contains(text))
    };
    let press = |update: i64, data: &str| {
        fake.change(|world| {
            world.updates.push(json!({
                "update_id": update,
                "callback_query": {
                    "id": "x", "from": {"id": OWNER}, "data": data,
                    "message": {"message_id": 77, "chat": {"id": OWNER}, "text": "?"},
                },
            }));
        });
    };
    fake.message(1, OWNER, "check the version of git");
    fake.wait_for("the request", said("Shall I be allowed to run"));
    let database = rusqlite::Connection::open(data_dir.join("wren.db")).expect("database");
    wait_for_row(
        &database,
        "the wait",
        "jobs WHERE id = 1 AND status = 'asking'",
    );
    drop(daemon);
    let daemon = fake.daemon(&data_dir);
    fake.message(2, OWNER, "/new");
    fake.wait_for("the new conversation", said("new conversation"));
    fake.message(3, OWNER, "how full is the disk?");
    fake.wait_for("another answer meanwhile", said("40% full"));
    fake.change(|world| assert!(!said("I got")(world), "she answered too early"));

    // Allowed for its own conversation, which is over once it is answered.
    press(4, "memory 1 chat");
    fake.wait_for("the word", said("I go on now"));
    fake.wait_for("the answer by itself", said("I got: exit code: 0"));
    wait_for_row(
        &database,
        "its end",
        "suggestions WHERE id = 1 AND status = 'removed'",
    );

    // Only a no ends in an answer without it.
    fake.message(5, OWNER, "check the version of git");
    fake.wait_for("the second request", said("memory 2 no"));
    press(6, "memory 2 no");
    fake.wait_for("the refusal", said("I got: The owner said no"));
    fake.change(|world| {
        let asked = world.sent.iter();
        let asked = asked.filter(|(_, body)| body.contains("Shall I be allowed"));
        assert_eq!(asked.count(), 2, "asked again");
    });

    drop(daemon);
    drop(database);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

/// The owner's own way: refused, asks how, sends the line back, chooses for
/// how long, and asks again.
#[test]
fn a_line_sent_back_to_her_gives_permission_for_as_long_as_chosen() {
    let data_dir = temp_data_dir("allow");
    let fake = Fake::start();
    let daemon = fake.daemon(&data_dir);
    let database = data_dir.join("wren.db");
    let mut update = 0;
    // Sends a message, and returns all that came back until `expected` did.
    let mut say = |text: &str, expected: &str| {
        update += 1;
        fake.change(|world| world.sent.clear());
        match text.strip_prefix("press ") {
            None => fake.message(update, OWNER, text),
            Some(data) => fake.change(|world| {
                world.updates.push(json!({
                    "update_id": update,
                    "callback_query": {
                        "id": "x", "from": {"id": OWNER}, "data": data,
                        "message": {"message_id": 77, "chat": {"id": OWNER}, "text": "?"},
                    },
                }));
            }),
        }
        fake.wait_for(expected, |world| {
            world.sent.iter().any(|(_, body)| body.contains(expected))
        });
        let world = fake.world.lock().expect("lock");
        let all: Vec<_> = world.sent.iter().map(|(_, body)| body.as_str()).collect();
        all.join("\n")
    };
    let ask = "only try it: the version of git?";
    let refused = "not on the owner's safe list";
    let line = "/allow run git --version";

    // Refused, and she knows the way.
    say(ask, refused);
    let told = say("how can I allow the version of git?", "Send me this");
    assert!(told.contains(line), "{told}");
    // Sent back, she asks for how long.
    let asked = say(line, "For how long?\"");
    for button in [
        "memory 1 once",
        "memory 1 chat",
        "memory 1 yes",
        "memory 1 no",
    ] {
        assert!(asked.contains(button), "{asked}");
    }
    say(ask, refused);

    // Once is for one answer.
    say("press memory 1 once", "Allowed, once.");
    say(ask, "git version");
    say(ask, refused);

    // For the conversation, until it ends.
    say(line, "For how long?\"");
    say("press memory 2 chat", "Allowed, for this conversation.");
    say(ask, "git version");
    say(ask, "git version");
    say("/new", "new conversation");
    say(ask, refused);

    // Always, until it is taken back.
    say(line, "For how long?\"");
    say("press memory 3 yes", "Allowed, always.");
    say(ask, "git version");
    say("/new", "new conversation");
    say(ask, "git version");
    say("/disallow 3", "no longer allowed");
    say(ask, refused);

    let database = rusqlite::Connection::open(database).expect("database");
    wait_for_row(
        &database,
        "the end of all three",
        "suggestions WHERE (SELECT count(*) FROM suggestions WHERE status = 'removed') = 3",
    );
    drop(daemon);
    drop(database);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn what_telegram_refuses_is_not_lost() {
    let data_dir = temp_data_dir("refused");
    let fake = Fake::start();
    fake.change(|world| world.telegram_refuses = true);
    fake.message(1, OWNER, "how full is the disk?");
    let daemon = fake.daemon(&data_dir);
    // The report with its formatting, without, and as a file.
    fake.wait_for("refused sends", |world| world.refused_sends >= 3);
    fake.change(|world| {
        assert!(world.sent.is_empty());
        world.telegram_refuses = false;
    });
    fake.wait_for("the answer", |world| answers(world) == 1);

    // Within the limit of a skill, but too long for a message: an emoji
    // counts double. The owner has to see all of it before approving.
    fake.message(2, OWNER, "plan the party");
    fake.wait_for("the suggestion", |world| {
        world.sent.iter().any(|(method, body)| {
            method == "sendDocument"
                && body.contains("filename=\"suggestion-1.md\"")
                && body.contains(&"🎉".repeat(2500))
                && body.contains("memory 1 yes")
        })
    });
    fake.change(|world| {
        world
            .updates
            .push(json!({"update_id": 3, "callback_query": {
                "id": "p", "from": {"id": OWNER}, "data": "memory 1 yes",
                "message": {"message_id": 9, "caption": "Shall I save these steps?"},
            }}));
    });
    fake.wait_for("the outcome", |world| {
        world.sent.iter().any(|(method, body)| {
            method == "editMessageCaption" && body.contains("steps?\\n\\nSaved")
        })
    });
    fake.message(4, OWNER, "/skill plan-party");
    fake.wait_for("the skill, cut to fit", |world| {
        world
            .sent
            .iter()
            .any(|(_, body)| body.contains("[cut to fit in one message]"))
    });

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn a_second_daemon_on_the_same_data_refuses_to_start() {
    let data_dir = temp_data_dir("second");
    let fake = Fake::start();
    fake.message(1, OWNER, "/status");
    let first = fake.daemon(&data_dir);
    fake.wait_for("the first daemon", |world| !world.sent.is_empty());

    let mut second = fake.daemon(&data_dir);
    let deadline = Instant::now() + PATIENCE;
    let status = loop {
        if let Some(status) = second.0.try_wait().expect("wait") {
            break status;
        }
        assert!(Instant::now() < deadline, "the second daemon kept running");
        thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(status.code(), Some(1));

    drop(first);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn a_used_up_day_pauses_her_until_the_limit_is_raised() {
    let data_dir = temp_data_dir("spending");
    std::fs::create_dir_all(&data_dir).expect("create");
    let limit = |dollars: &str| {
        let line = format!("WREN_DAILY_LIMIT_USD={dollars}");
        std::fs::write(data_dir.join("wren.env"), line).expect("write");
    };
    let said = |text: &'static str| {
        move |world: &World| {
            world
                .sent
                .iter()
                .filter(|(_, body)| body.contains(text))
                .count()
        }
    };
    limit("0.50");
    let fake = Fake::start();
    fake.change(|world| {
        world.cost = Some(0.5);
        world.site = "up";
    });
    let daemon = fake.daemon(&data_dir);

    fake.message(1, OWNER, "how full is the disk?");
    fake.wait_for("the answer", |world| answers(world) == 1);
    fake.wait_for("the news", |world| {
        said("I am pausing: today's")(world) == 1
    });
    fake.message(2, OWNER, "how full is the disk now?");
    fake.message(3, OWNER, "/watch every 30m is the site up?");
    fake.wait_for("the refusal", |world| {
        said("That did not work: today's spending limit of $0.50 is used up")(world) == 1
    });
    fake.message(4, OWNER, "/spending");
    fake.wait_for("the sums", |world| {
        said("Spent today: $0.50 of $0.50")(world) == 1
            && said("job 1: how full is the disk?")(world) == 1
    });
    // A restart changes nothing.
    drop(daemon);
    let daemon = fake.daemon(&data_dir);
    thread::sleep(Duration::from_secs(3));
    fake.change(|world| {
        assert_eq!(world.model_calls, 1, "asked although the money was gone");
        assert_eq!(world.checks, 0, "checked although the money was gone");
        assert_eq!(said("I am pausing")(world), 1, "said it twice");
    });

    // Without another restart.
    limit("2.00");
    fake.wait_for("the paused check", |world| world.checks > 0);
    fake.message(5, OWNER, "how full is the disk today?");
    fake.wait_for("the second answer", |world| world.model_calls == 2);

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

fn wren(data_dir: &PathBuf, arguments: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_wren"))
        .args(arguments)
        .env("WREN_DATA_DIR", data_dir)
        .output()
        .expect("runs");
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

#[test]
fn an_update_needs_setting_up_and_its_result_reaches_the_owner() {
    let data_dir = temp_data_dir("update");
    let fake = Fake::start();
    fake.message(1, OWNER, "/update");
    let daemon = fake.daemon(&data_dir);
    fake.wait_for("the answer", |world| world.sent.len() == 1);
    fake.change(|world| assert!(world.sent[0].1.contains("is not set up on the server")));
    assert!(!data_dir.join("update-requested").exists());

    // As the update does it. The same result twice is news twice.
    for count in 2..=3 {
        assert!(wren(&data_dir, &["tell", "Already up to date."]).0);
        fake.wait_for("the result", |world| world.sent.len() == count);
    }
    fake.change(|world| assert!(world.sent[2].1.contains("Already up to date.")));

    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn a_backup_brings_back_what_she_knew() {
    let data_dir = temp_data_dir("backup");
    let fake = Fake::start();
    let said = |text: &'static str| {
        move |world: &World| world.sent.iter().any(|(_, body)| body.contains(text))
    };
    let daemon = fake.daemon(&data_dir);
    fake.message(1, OWNER, "please remember where I live");
    fake.wait_for("the suggestion", said("Lives in Springfield"));
    assert!(wren(&data_dir, &["memory", "approve", "1"]).0);
    let (made, backup) = wren(&data_dir, &["backup"]);
    assert!(made, "{backup}");
    let name = backup.split(' ').nth(1).expect("a name").to_owned();
    let (restored, why) = wren(&data_dir, &["restore", &name]);
    assert!(!restored && why.contains("Stop her first"), "{why}");
    drop(daemon);

    std::fs::remove_dir_all(data_dir.join("memory")).expect("lose it");
    std::fs::write(data_dir.join("wren.db"), "damaged").expect("damage it");
    let (_, names) = wren(&data_dir, &["restore"]);
    assert!(names.contains(&name), "{names}");
    let (restored, how) = wren(&data_dir, &["restore", &name]);
    assert!(restored, "{how}");

    let daemon = fake.daemon(&data_dir);
    fake.message(2, OWNER, "where do I live?");
    fake.wait_for("what she knew", said("known: true"));
    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}

#[test]
fn a_change_cut_off_by_a_crash_is_finished_at_the_next_start() {
    let data_dir = temp_data_dir("cut-off");
    let server = temp_data_dir("cut-off-server");
    std::fs::create_dir_all(&server).expect("create");
    let config = server.join("app.conf");
    std::fs::write(&config, "weekly\nrotate 52\n").expect("write");
    let fake = Fake::start();
    fake.change(|world| world.config = config.to_str().expect("a plain path").to_owned());
    let said = |text: &'static str| {
        move |world: &World| world.sent.iter().any(|(_, body)| body.contains(text))
    };
    fake.message(1, OWNER, "how full is the disk?");
    let daemon = fake.daemon(&data_dir);
    fake.wait_for("the answer", |world| answers(world) == 1);
    let journal = data_dir.join("memory").join("journal");
    fake.wait_for("the journal", |_| journal.exists());
    fake.message(2, OWNER, "/review");
    fake.wait_for("the suggestion", said("Shall I change the file"));
    drop(daemon);

    // As a crash in the middle of writing the approved change leaves it.
    let changes = data_dir.join("changes");
    std::fs::create_dir_all(&changes).expect("create");
    std::fs::write(changes.join("1.before"), "weekly\nrotate 52\n").expect("write");
    std::fs::write(changes.join("1.applying"), "weekly\nrotate 4\n").expect("write");
    std::fs::write(&config, "week").expect("write");

    let daemon = fake.daemon(&data_dir);
    fake.wait_for("the news", said("I was cut off while carrying out"));
    let text = std::fs::read_to_string(&config).expect("read");
    assert_eq!(text, "weekly\nrotate 4\n");
    let (_, history) = wren(&data_dir, &["memory", "history"]);
    assert!(history.contains("approved  suggestion 1"), "{history}");
    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
    std::fs::remove_dir_all(&server).expect("clean up");
}

#[test]
fn the_monitor_hears_from_her_only_while_the_chat_works() {
    let data_dir = temp_data_dir("heartbeat");
    std::fs::create_dir_all(&data_dir).expect("create");
    let fake = Fake::start();
    let line = format!("WREN_HEARTBEAT_URL={}/ping/secret", fake.address);
    std::fs::write(data_dir.join("wren.env"), line).expect("write");
    fake.change(|world| world.telegram_down = true);
    let daemon = fake.daemon(&data_dir);
    fake.wait_for("some refused polls", |world| world.refused_polls > 1);
    fake.change(|world| {
        assert_eq!(world.pings, 0, "all is not well");
        world.telegram_down = false;
    });
    fake.wait_for("a sign of life", |world| world.pings > 0);
    thread::sleep(Duration::from_secs(3));
    fake.change(|world| assert_eq!(world.pings, 1, "every few minutes is enough"));
    drop(daemon);
    std::fs::remove_dir_all(&data_dir).expect("clean up");
}
