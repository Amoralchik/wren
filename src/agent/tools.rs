//! The two read-only tools: a shell command checked against the owner's
//! safe list, and a file read inside the folders the owner allows.
//!
//! Commands never go through a shell. The command line is split on
//! whitespace and the program is started directly, so pipes, redirects and
//! substitutions cannot happen.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use super::model::ToolSpec;
use super::redact::{REDACTED, redact};
use super::{SECRET_ENV, truncate};
use crate::changes::shown_path;
use crate::suggestions::Target;

/// Name of the tool that writes to a job's notes.
pub const NOTE: &str = "note";
/// The argument that says in plain words what a call is for. Only the owner
/// reads it, so a call without it works too.
pub const DOING: &str = "doing";
pub const SEARCH_JOURNAL: &str = "search_journal";
pub const USE_SKILL: &str = "use_skill";
pub const PROPOSE_CHANGE: &str = "propose_change";
pub const PROPOSE_TRIGGER: &str = "propose_trigger";
pub const PROPOSE_ACCESS: &str = "propose_access";

/// The lists only the owner edits, in the data folder.
pub const SAFE_COMMANDS: &str = "safe-commands.txt";
pub const SAFE_FOLDERS: &str = "safe-folders.txt";

const MAX_OUTPUT_CHARS: usize = 16_000;
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// More than the model ever sees; the rest of a chatty command is dropped.
const MAX_COMMAND_BYTES: usize = 1024 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for the rest of the output once a command has ended.
/// Something it started can hold the pipes open for as long as it runs.
const OUTPUT_TIMEOUT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(25);
const SHELL_SYNTAX: &[char] = &[
    ';', '|', '&', '>', '<', '`', '$', '(', ')', '{', '}', '"', '\'', '\\', '\n', '\r',
];

pub struct Tools {
    safe_commands: Vec<SafeCommand>,
    /// The real paths of the folders and files she may read.
    safe_folders: Vec<PathBuf>,
    /// What the owner allowed for one job or one conversation only.
    temporary: Vec<Temporary>,
    /// Wren's own secret values, blanked out of everything the tools return.
    secrets: Vec<String>,
}

/// A permission that ends by itself.
struct Temporary {
    id: i64,
    /// For one job only, and not for a conversation.
    once: bool,
    /// Holds this one permission.
    allows: Allows,
}

enum Allows {
    Command(Vec<String>),
    Path(PathBuf),
}

/// One line of the safe list, split into words.
#[derive(Debug, PartialEq)]
struct SafeCommand {
    words: Vec<String>,
    extra: Extra,
}

/// What may follow the words of a safe command.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Extra {
    /// Written as `=command`.
    Nothing,
    /// Names and paths, but no options: an option can turn a harmless command
    /// into one that prints a secret or reaches another server.
    Names,
    /// Written as `command *`.
    Anything,
}

impl Tools {
    /// Loads the owner's two lists. What is not on them is not allowed, so a
    /// missing file allows nothing.
    pub fn load(data_dir: &Path, secrets: Vec<String>) -> Self {
        let list = |name| std::fs::read_to_string(data_dir.join(name)).unwrap_or_default();
        Self {
            safe_commands: parse_safe_list(&list(SAFE_COMMANDS)),
            safe_folders: parse_safe_folders(&list(SAFE_FOLDERS)),
            temporary: Vec::new(),
            secrets,
        }
    }

    /// Adds what the owner allowed by approving a suggestion.
    pub fn allow(&mut self, target: &Target) {
        match allows(target) {
            // Never read as a line of the list: a "*" in it is just a "*".
            Some(Allows::Command(words)) => self.safe_commands.push(SafeCommand {
                words,
                extra: Extra::Nothing,
            }),
            Some(Allows::Path(real)) => self.safe_folders.push(real),
            None => {}
        }
    }

    /// Adds what the owner allowed for this job, or for its conversation.
    pub fn allow_for_now(&mut self, id: i64, once: bool, target: &Target) {
        if let Some(allows) = allows(target) {
            self.temporary.push(Temporary { id, once, allows });
        }
    }

    /// The one-time permission that a tool call would use up, if it needs one.
    pub fn uses_up(&self, name: &str, arguments: &str) -> Option<i64> {
        let fits: Vec<&Temporary> = match name {
            "shell" => {
                let command = string_argument(arguments, "command").ok()?;
                let words = plain_words(&command).ok()?;
                if self.is_listed(&words) {
                    return None;
                }
                self.temporary.iter().filter(|t| t.runs(&words)).collect()
            }
            "read_file" => {
                let path = string_argument(arguments, "path").ok()?;
                let real = Path::new(&path).canonicalize().ok()?;
                if self.safe_folders.iter().any(|safe| real.starts_with(safe)) {
                    return None;
                }
                self.temporary.iter().filter(|t| t.reads(&real)).collect()
            }
            _ => return None,
        };
        if fits.iter().any(|temporary| !temporary.once) {
            return None;
        }
        fits.first().map(|temporary| temporary.id)
    }

    pub fn specs() -> Vec<ToolSpec> {
        vec![
            ToolSpec::function(
                "shell",
                "Run one read-only command on the server and get its output. \
                 Only commands on the owner's safe list run. Plain program and arguments only: \
                 no pipes, redirects, quotes or variables.",
                json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "For example: df -h"},
                        DOING: doing()
                    },
                    "required": ["command", DOING]
                }),
            ),
            ToolSpec::function(
                "read_file",
                "Read a text file on the server, in the folders the owner allows. \
                 What looks like a password or a key is replaced by [redacted].",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path of the file"},
                        DOING: doing()
                    },
                    "required": ["path", DOING]
                }),
            ),
        ]
    }

    /// The search in earlier jobs. The agent handles it itself.
    pub fn journal_spec() -> ToolSpec {
        ToolSpec::function(
            SEARCH_JOURNAL,
            "Search the journal of earlier jobs: one line per job, with its date, what was asked \
             and the start of the answer.",
            json!({
                "type": "object",
                "properties": {
                    "words": {
                        "type": "string",
                        "description": "Words that must all be in the line. Few and short is best"
                    }
                },
                "required": ["words"]
            }),
        )
    }

    /// Loads a skill from the list in the system prompt. The agent handles it
    /// itself.
    pub fn skill_spec() -> ToolSpec {
        ToolSpec::function(
            USE_SKILL,
            "Load the saved steps for a task from the list of skills.",
            json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "The skill's name from the list"}
                },
                "required": ["name"]
            }),
        )
    }

    /// The extra tool of an investigation. The agent handles it itself.
    pub fn note_spec() -> ToolSpec {
        ToolSpec::function(
            NOTE,
            "Write down a finding or a next step. Notes stay with you to the end of the job, \
             while old tool results are dropped when the job gets long.",
            json!({
                "type": "object",
                "properties": {
                    "text": {"type": "string", "description": "One finding, with its evidence"}
                },
                "required": ["text"]
            }),
        )
    }

    /// The extra tool of a review. The agent handles it itself.
    pub fn propose_spec() -> ToolSpec {
        ToolSpec::function(
            PROPOSE_CHANGE,
            "Suggest a change to one text file on the server. Nothing changes now: the owner gets \
             the diff, and it is applied only if they approve. Read the file first.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Absolute path of the file"},
                    "old_text": {
                        "type": "string",
                        "description": "The whole lines to replace, exactly as in the file, with \
                            enough lines around them to be there only once. Leave it out to \
                            create a new file"
                    },
                    "new_text": {
                        "type": "string",
                        "description": "What to put in their place. Empty to remove them"
                    },
                    "why": {
                        "type": "string",
                        "description": "One or two sentences for the owner: the problem, with \
                            its evidence, and what this improves"
                    }
                },
                "required": ["path", "new_text", "why"]
            }),
        )
    }

    /// The extra tool of what the owner asks. The agent handles it itself.
    pub fn trigger_spec() -> ToolSpec {
        ToolSpec::function(
            PROPOSE_TRIGGER,
            "Suggest a trigger: a task you do each time something happens, such as a release note \
             after each merge. Only when the owner asks for that. A command is run once a minute, \
             without you, and when it returns something new you get the task with its output \
             before and now. Nothing is set up until the owner approves it. To only hear about a \
             change, a watch is enough: the owner adds one with /watch.",
            json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "An allowed command whose output changes only when \
                            it happens. For a merge to main: \
                            git ls-remote https://github.com/me/myapp refs/heads/main"
                    },
                    "task": {
                        "type": "string",
                        "description": "What to do each time, complete in itself: you will not \
                            see this conversation then. Name the commands to run, which must be \
                            allowed too, and what the owner wants to get"
                    },
                    "why": {
                        "type": "string",
                        "description": "One sentence for the owner: when this will run, and what \
                            they will get"
                    }
                },
                "required": ["command", "task", "why"]
            }),
        )
    }

    /// The other extra tool of what the owner asks. The agent handles it
    /// itself.
    pub fn access_spec() -> ToolSpec {
        ToolSpec::function(
            PROPOSE_ACCESS,
            "Ask the owner to allow one more command, or one more folder or file to read. Give \
             either `command` or `path`. It returns their answer when they can give one now.",
            json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The exact command, with all its options and arguments. \
                            Only one that changes nothing. For example: hermes --version"
                    },
                    "path": {
                        "type": "string",
                        "description": "Absolute path of the folder or file, as narrow as will do"
                    },
                    "why": {
                        "type": "string",
                        "description": "One sentence for the owner: what it shows, and what you \
                            need it for"
                    }
                },
                "required": ["why"]
            }),
        )
    }

    /// Runs one tool call. The result is raw: see `presentable`.
    pub fn run(&self, name: &str, arguments: &str) -> Result<String, String> {
        match name {
            "shell" => string_argument(arguments, "command").and_then(|c| self.shell(&c)),
            "read_file" => string_argument(arguments, "path").and_then(|p| self.read_file(&p)),
            other => Err(format!("unknown tool '{other}'")),
        }
    }

    /// What the model and the log may see of a tool result: without secrets,
    /// and not too long.
    pub fn presentable(&self, output: String) -> String {
        let output = self.secrets.iter().fold(output, |text, secret| {
            text.replace(secret.as_str(), REDACTED)
        });
        // Before cutting: half a secret would not be recognised.
        truncate(&redact(&output), MAX_OUTPUT_CHARS)
    }

    /// Runs the check of a trigger and returns what it printed, ready to
    /// compare and to show. Anything but a clean, whole result is an error:
    /// it must not pass for something new.
    pub fn check(&self, command: &str) -> Result<String, String> {
        let words = plain_words(command)?;
        if self.is_safe(&words) && !self.is_listed(&words) {
            return Err(format!(
                "'{command}' is allowed for a while only, and a trigger needs it always"
            ));
        }
        let ran = self.start(command)?;
        if !ran.status.is_some_and(|status| status.success()) || !ran.complete {
            let said = self.presentable(ran.text());
            return Err(format!("'{command}' failed: {}", truncate(&said, 500)));
        }
        if ran.stdout.chars().count() > MAX_OUTPUT_CHARS {
            return Err(format!(
                "'{command}' prints more than {MAX_OUTPUT_CHARS} characters, too much to compare"
            ));
        }
        Ok(self.presentable(ran.stdout))
    }

    fn read_file(&self, path: &str) -> Result<String, String> {
        // Everything below is about the file a symlink leads to.
        let real = Path::new(path)
            .canonicalize()
            .map_err(|error| format!("could not open '{path}': {error}"))?;
        if !self.may_read(&real) {
            return Err(format!(
                "'{path}' is not in a folder the owner allows, so it was not read"
            ));
        }
        if is_secret_file(Path::new(path)) || is_secret_file(&real) {
            return Err(format!(
                "'{path}' looks like a secret or key file, so it was not read"
            ));
        }
        read_text(&real).map_err(|error| format!("could not read '{path}': {error}"))
    }

    fn shell(&self, command: &str) -> Result<String, String> {
        self.start(command).map(|ran| ran.text())
    }

    /// Runs a command, if it is on the owner's list.
    fn start(&self, command: &str) -> Result<Ran, String> {
        let words = plain_words(command)?;
        if !self.is_safe(&words) {
            return Err(format!(
                "'{command}' is not on the owner's safe list, so it was not run. \
                 Options need to be on the list too"
            ));
        }
        run_command(&words, COMMAND_TIMEOUT)
    }

    /// Whether a real path is in a folder the owner allows.
    pub fn may_read(&self, real: &Path) -> bool {
        self.safe_folders.iter().any(|safe| real.starts_with(safe))
            || self.temporary.iter().any(|temporary| temporary.reads(real))
    }

    pub fn is_safe(&self, words: &[&str]) -> bool {
        self.is_listed(words) || self.temporary.iter().any(|temporary| temporary.runs(words))
    }

    /// Whether a command is allowed for good.
    fn is_listed(&self, words: &[&str]) -> bool {
        !words.is_empty()
            && self.safe_commands.iter().any(|safe| {
                let Some((start, extra)) = words.split_at_checked(safe.words.len()) else {
                    return false;
                };
                let extra_fits = match safe.extra {
                    Extra::Nothing => extra.is_empty(),
                    Extra::Names => !extra.iter().any(|word| word.starts_with('-')),
                    Extra::Anything => true,
                };
                extra_fits && safe.words == start
            })
    }
}

impl Temporary {
    fn runs(&self, words: &[&str]) -> bool {
        matches!(&self.allows, Allows::Command(allowed) if allowed == words)
    }

    fn reads(&self, real: &Path) -> bool {
        matches!(&self.allows, Allows::Path(allowed) if real.starts_with(allowed))
    }
}

fn allows(target: &Target) -> Option<Allows> {
    match target {
        Target::Command(command) => Some(Allows::Command(
            command.split_whitespace().map(str::to_owned).collect(),
        )),
        Target::Path(path) => {
            // When it leads somewhere else by now, that was not approved.
            let real = Path::new(path).canonicalize().ok()?;
            (shown_path(&real) == *path).then_some(Allows::Path(real))
        }
        _ => None,
    }
}

/// Splits a command into words. There is no shell to understand more.
pub fn plain_words(command: &str) -> Result<Vec<&str>, String> {
    if command.contains(SHELL_SYNTAX) {
        return Err(
            "shell syntax is not available; give one plain command with its arguments".to_owned(),
        );
    }
    Ok(command.split_whitespace().collect())
}

fn doing() -> serde_json::Value {
    json!({
        "type": "string",
        "description": "What you are doing, for the owner who watches: two to six plain words in \
            their language, such as: Checking the disk space"
    })
}

/// The lines of a list, without blank ones and `#` comments.
pub fn entries(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
}

/// One absolute path per line. One that does not exist allows nothing.
fn parse_safe_folders(text: &str) -> Vec<PathBuf> {
    entries(text)
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .filter_map(|path| path.canonicalize().ok())
        .collect()
}

/// One command per line. Names and paths may follow it. `=command` allows
/// nothing more, and `command *` allows options too.
fn parse_safe_list(text: &str) -> Vec<SafeCommand> {
    entries(text)
        .map(|line| {
            let (extra, command) = if let Some(command) = line.strip_prefix('=') {
                (Extra::Nothing, command)
            } else if let Some(command) = line.strip_suffix(" *") {
                (Extra::Anything, command)
            } else {
                (Extra::Names, line)
            };
            SafeCommand {
                words: command.split_whitespace().map(str::to_owned).collect(),
                extra,
            }
        })
        // A bare "=" has no words and allows nothing.
        .filter(|safe| !safe.words.is_empty())
        .collect()
}

pub fn string_argument(arguments: &str, key: &str) -> Result<String, String> {
    let value: serde_json::Value = serde_json::from_str(arguments)
        .map_err(|error| format!("the tool arguments are not valid JSON: {error}"))?;
    value
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("missing string argument '{key}'"))
}

/// A command that has ended.
struct Ran {
    /// `None` when it took too long and was killed.
    status: Option<ExitStatus>,
    timeout: Duration,
    stdout: String,
    stderr: String,
    /// Whether that is all of its output.
    complete: bool,
}

impl Ran {
    /// What the model gets to read.
    fn text(&self) -> String {
        let header = match self.status {
            Some(status) => match status.code() {
                Some(code) => format!("exit code: {code}"),
                None => "ended by a signal".to_owned(),
            },
            None => format!("killed after {} seconds", self.timeout.as_secs()),
        };
        let mut output = format!("{header}\n{}", self.stdout);
        if !self.stderr.trim().is_empty() {
            output.push_str("\nstderr:\n");
            output.push_str(&self.stderr);
        }
        if !self.complete {
            output.push_str("\n[it left something running, so some output may be missing]");
        }
        output
    }
}

fn run_command(words: &[&str], timeout: Duration) -> Result<Ran, String> {
    let mut command = Command::new(words[0]);
    for name in SECRET_ENV {
        command.env_remove(name);
    }
    // A group of its own, so all it starts can be stopped with it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command
        .args(&words[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("could not start '{}': {error}", words[0]))?;

    // Drain both pipes on their own threads so a chatty command cannot block.
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
            Ok(None) => {
                kill_group(&child);
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(error) => return Err(format!("could not wait for the command: {error}")),
        }
    };

    let ended = |timeout| {
        let deadline = Instant::now() + timeout;
        while !(stdout.is_finished() && stderr.is_finished()) {
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(POLL);
        }
        true
    };
    let complete = ended(OUTPUT_TIMEOUT);
    if !complete {
        // Its threads end with the pipes. Never wait for that: whatever holds
        // them open may have left the group.
        kill_group(&child);
        ended(POLL * 4);
    }
    Ok(Ran {
        status,
        timeout,
        stdout: stdout.text(),
        stderr: stderr.text(),
        complete,
    })
}

/// Kills a command with everything it started. The standard library kills
/// single processes only.
fn kill_group(child: &Child) {
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", child.id())])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    let _ = child;
}

/// Output that is read on a thread of its own, as far as it got.
struct Drain {
    thread: thread::JoinHandle<()>,
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl Drain {
    fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    fn text(&self) -> String {
        let bytes = self.bytes.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> Drain {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let kept = Arc::clone(&bytes);
    let thread = thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0; 8192];
        // Reads on when enough is kept, so the command is not stuck on a full
        // pipe.
        loop {
            let length = match pipe.read(&mut chunk) {
                Ok(0) => return,
                Ok(length) => length,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            };
            let mut kept = kept.lock().unwrap_or_else(PoisonError::into_inner);
            let room = MAX_COMMAND_BYTES.saturating_sub(kept.len());
            kept.extend_from_slice(&chunk[..length.min(room)]);
        }
    });
    Drain { thread, bytes }
}

fn read_text(path: &Path) -> std::io::Result<String> {
    // Opening a pipe or a device could block the worker forever.
    if !std::fs::metadata(path)?.is_file() {
        return Err(std::io::Error::other("it is not a regular file"));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES)
        .read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// A small denylist so obvious secrets never reach the model provider.
pub fn is_secret_file(path: &Path) -> bool {
    path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy().to_lowercase();
        let extension = Path::new(&name)
            .extension()
            .map(|e| e.to_string_lossy().into_owned());
        name == ".ssh"
            || name == ".gnupg"
            || name == ".aws"
            || name == "shadow"
            || name == "gshadow"
            || name == ".netrc"
            || name == ".pgpass"
            || name == ".git-credentials"
            || name == ".kube"
            || name == ".docker"
            || name == ".npmrc"
            || name == ".pypirc"
            || name == ".password-store"
            || name == "credentials"
            || name == "credentials.json"
            || name == "auth.json"
            // /proc/<pid>/environ holds the keys a process was started with.
            || name == "environ"
            || name.starts_with(".env")
            || name.starts_with("id_rsa")
            || name.starts_with("id_ed25519")
            || name.starts_with("id_ecdsa")
            || matches!(extension.as_deref(), Some("env" | "pem" | "key" | "pfx" | "p12"))
    })
}

#[cfg(test)]
mod tests {
    use super::{
        SAFE_FOLDERS, Tools, is_secret_file, parse_safe_folders, parse_safe_list, run_command,
    };
    use std::path::Path;
    use std::time::{Duration, Instant};

    /// Tools whose results come as the model sees them.
    struct Presented(Tools);

    impl std::ops::Deref for Presented {
        type Target = Tools;
        fn deref(&self) -> &Tools {
            &self.0
        }
    }

    impl Presented {
        fn run(&self, name: &str, arguments: &str) -> String {
            let result = self.0.run(name, arguments);
            self.presentable(result.unwrap_or_else(|error| format!("error: {error}")))
        }
    }

    fn tools(safe_list: &str) -> Presented {
        Presented(Tools {
            safe_commands: parse_safe_list(safe_list),
            // The tests keep their files in these two.
            safe_folders: parse_safe_folders(&format!(
                "{}\n{}",
                std::env::temp_dir().display(),
                env!("CARGO_MANIFEST_DIR")
            )),
            temporary: Vec::new(),
            secrets: vec!["s3cret-key".to_owned()],
        })
    }

    #[test]
    fn safe_list_skips_comments_and_blank_lines() {
        let list = parse_safe_list("# read-only\n\ndf -h\n  git status  \n");
        let words: Vec<_> = list.iter().map(|safe| safe.words.join(" ")).collect();
        assert_eq!(words, ["df -h", "git status"]);
    }

    #[test]
    fn an_exact_line_allows_no_extra_arguments() {
        let tools = tools("=ss -tlnp\n=\n");
        assert!(tools.is_safe(&["ss", "-tlnp"]));
        assert!(!tools.is_safe(&["ss", "-tlnp", "-K"]));
        assert!(!tools.is_safe(&["ss"]));
        assert!(!tools.is_safe(&["rm", "x"]));
    }

    #[test]
    fn her_own_secrets_are_blanked_out_of_tool_output() {
        let path = std::env::temp_dir().join(format!("wren-redact-{}", std::process::id()));
        std::fs::write(&path, "key: s3cret-key!\nDB_PASSWORD=x").expect("write");
        let arguments = serde_json::json!({ "path": path }).to_string();
        let output = tools("").run("read_file", &arguments);
        std::fs::remove_file(&path).expect("clean up");
        assert_eq!(output, "key: [redacted]!\nDB_PASSWORD=[redacted]");
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_to_a_secret_is_refused() {
        let dir = std::env::temp_dir().join(format!("wren-symlink-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create");
        std::fs::write(dir.join("site.key"), "private").expect("write");
        std::os::unix::fs::symlink(dir.join("site.key"), dir.join("notes.txt")).expect("link");
        let arguments = serde_json::json!({ "path": dir.join("notes.txt") }).to_string();
        let output = tools("").run("read_file", &arguments);
        std::fs::remove_dir_all(&dir).expect("clean up");
        assert!(output.contains("was not read"), "{output}");
    }

    #[test]
    fn read_file_refuses_what_is_not_a_regular_file() {
        let arguments = serde_json::json!({ "path": std::env::temp_dir() }).to_string();
        let output = tools("").run("read_file", &arguments);
        assert!(output.contains("not a regular file"), "{output}");
    }

    #[test]
    fn a_listed_command_allows_more_names_but_options_only_with_a_star() {
        let tools = tools("git status\ndf *\ndu -sh\nsystemctl status\n *\n");
        assert!(tools.is_safe(&["git", "status", "src"]));
        assert!(!tools.is_safe(&["git", "status", "--short"]));
        assert!(tools.is_safe(&["df"]));
        assert!(tools.is_safe(&["df", "-h", "/srv"]));
        assert!(tools.is_safe(&["du", "-sh", "/srv"]));
        // Prints the file in its error message.
        assert!(!tools.is_safe(&["du", "-sh", "--files0-from=/srv/app/.env"]));
        // Connects to another server.
        assert!(!tools.is_safe(&["systemctl", "status", "-H", "example.com"]));
        assert!(!tools.is_safe(&["systemctl", "status", "nginx", "-Hexample.com"]));
        assert!(!tools.is_safe(&["git", "push"]));
        assert!(!tools.is_safe(&["git"]));
        assert!(!tools.is_safe(&[]));
    }

    #[test]
    fn the_example_list_has_no_known_holes() {
        let tools = tools(include_str!("../../docs/safe-commands.example.txt"));
        assert!(tools.is_safe(&["df", "-h"]));
        assert!(tools.is_safe(&["systemctl", "status", "nginx"]));
        for command in [
            "du -sh --files0-from=/srv/app/.env",
            "systemctl status -H example.com",
            "systemctl list-units --host=example.com",
            "git status --pathspec-from-file=/srv/app/.env",
            "docker ps -a --format x",
            "ps aux e",
        ] {
            let words: Vec<&str> = command.split(' ').collect();
            assert!(!tools.is_safe(&words), "{command}");
        }
    }

    #[test]
    fn files_outside_the_allowed_folders_are_not_read() {
        let root = std::env::temp_dir().join(format!("wren-folders-{}", std::process::id()));
        let (open, closed) = (root.join("open"), root.join("open-not"));
        let list = format!("# mine\n{}\nrelative\n/no/such/folder\n", open.display());
        for folder in [&open, &closed] {
            std::fs::create_dir_all(folder).expect("create");
            std::fs::write(folder.join("a.txt"), "hello").expect("write");
        }
        std::fs::write(root.join(SAFE_FOLDERS), list).expect("write");
        let read = |tools: &Tools, path: &Path| {
            let arguments = serde_json::json!({ "path": path }).to_string();
            tools
                .run("read_file", &arguments)
                .unwrap_or_else(|error| error)
        };
        let tools = Tools::load(&root, Vec::new());
        let inside = read(&tools, &open.join("a.txt"));
        let beside = read(&tools, &closed.join("a.txt"));
        let sneaky = read(&tools, &open.join("..").join("open-not").join("a.txt"));
        std::fs::remove_file(root.join(SAFE_FOLDERS)).expect("remove");
        let without_a_list = read(&Tools::load(&root, Vec::new()), &open.join("a.txt"));
        std::fs::remove_dir_all(&root).expect("clean up");

        assert_eq!(inside, "hello");
        for refused in [beside, sneaky, without_a_list] {
            assert!(refused.contains("not in a folder"), "{refused}");
        }
    }

    #[test]
    fn unlisted_commands_are_refused_without_running() {
        let output = tools("df").run("shell", r#"{"command":"rm -rf /tmp/x"}"#);
        assert!(output.contains("not on the owner's safe list"), "{output}");
    }

    #[test]
    fn shell_syntax_is_refused_even_after_a_safe_command() {
        let tools = tools("df");
        for command in [
            "df -h; rm x",
            "df | sh",
            "df > /tmp/x",
            "df $(id)",
            "df `id`",
        ] {
            let arguments = serde_json::json!({ "command": command }).to_string();
            let output = tools.run("shell", &arguments);
            assert!(output.contains("shell syntax is not available"), "{output}");
        }
    }

    #[test]
    fn an_empty_safe_list_allows_nothing() {
        let output = tools("").run("shell", r#"{"command":"df -h"}"#);
        assert!(output.starts_with("error:"), "{output}");
    }

    #[test]
    fn a_safe_command_runs_and_reports_its_exit_code() {
        let output = tools("cargo --version").run("shell", r#"{"command":"cargo --version"}"#);
        assert!(output.starts_with("exit code: 0\ncargo "), "{output}");
    }

    /// What a command starts can hold its pipes open long after it ended.
    #[test]
    fn a_check_returns_the_plain_output_and_a_failure_is_an_error() {
        let tools = tools("git *");
        let version = tools.check("git --version").expect("works");
        assert!(version.starts_with("git version"), "{version}");
        let failed = tools.check("git no-such-command").expect_err("fails");
        assert!(failed.contains("exit code: 1"), "{failed}");
        let refused = tools.check("whoami").expect_err("not listed");
        assert!(refused.contains("not on the owner's safe list"));
    }

    #[test]
    fn a_command_that_leaves_something_running_is_not_waited_for() {
        #[cfg(unix)]
        let (ends, hangs) = (
            ["sh", "-c", "echo hi; sleep 9 &"],
            ["sh", "-c", "echo hi; sleep 9 & sleep 9"],
        );
        #[cfg(windows)]
        let (ends, hangs) = (
            ["cmd", "/c", "echo hi& start /b ping -n 9 127.0.0.1"],
            [
                "cmd",
                "/c",
                "echo hi& start /b ping -n 9 127.0.0.1& ping -n 9 127.0.0.1",
            ],
        );
        for (words, header) in [(ends, "exit code: 0"), (hangs, "killed after 1 seconds")] {
            let started = Instant::now();
            let output = run_command(&words, Duration::from_secs(1))
                .expect("runs")
                .text();
            assert!(started.elapsed() < Duration::from_secs(6), "{output}");
            assert!(output.starts_with(header), "{output}");
            assert!(output.contains("hi"), "{output}");
        }
    }

    #[test]
    fn bad_arguments_and_unknown_tools_come_back_as_errors() {
        let tools = tools("df");
        assert!(tools.run("shell", "not json").starts_with("error:"));
        assert!(tools.run("shell", "{}").contains("missing string argument"));
        assert!(tools.run("dance", "{}").contains("unknown tool"));
    }

    #[test]
    fn read_file_reads_text_and_refuses_secrets() {
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let arguments = serde_json::json!({ "path": manifest }).to_string();
        assert!(
            tools("")
                .run("read_file", &arguments)
                .contains("name = \"wren\"")
        );

        let path = std::env::temp_dir().join(format!("wren-{}.env", std::process::id()));
        std::fs::write(&path, "A=1").expect("write");
        let arguments = serde_json::json!({ "path": path }).to_string();
        let output = tools("").run("read_file", &arguments);
        std::fs::remove_file(&path).expect("clean up");
        assert!(output.contains("looks like a secret"), "{output}");
    }

    #[test]
    fn secret_looking_paths() {
        for path in [
            "/srv/app/.env",
            "/srv/app/.env.production",
            "/root/.ssh/id_ed25519",
            "/etc/shadow",
            "/etc/ssl/site.key",
            "/x/cert.PEM",
            "/etc/wren/wren.env",
            "/proc/self/environ",
        ] {
            assert!(is_secret_file(Path::new(path)), "{path}");
        }
        for path in [
            "/etc/nginx/nginx.conf",
            "/var/log/syslog",
            "/srv/app/README.md",
        ] {
            assert!(!is_secret_file(Path::new(path)), "{path}");
        }
    }
}
