//! The two read-only tools: a shell command checked against the owner's
//! safe list, and a file read.
//!
//! Commands never go through a shell. The command line is split on
//! whitespace and the program is started directly, so pipes, redirects and
//! substitutions cannot happen.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

use super::model::ToolSpec;
use super::{SECRET_ENV, truncate};

/// Name of the tool that writes to a job's notes.
pub const NOTE: &str = "note";
pub const SEARCH_JOURNAL: &str = "search_journal";
pub const USE_SKILL: &str = "use_skill";
pub const PROPOSE_CHANGE: &str = "propose_change";

const MAX_OUTPUT_CHARS: usize = 16_000;
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// More than the model ever sees; the rest of a chatty command is dropped.
const MAX_COMMAND_BYTES: u64 = 1024 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
const SHELL_SYNTAX: &[char] = &[
    ';', '|', '&', '>', '<', '`', '$', '(', ')', '{', '}', '"', '\'', '\\', '\n', '\r',
];

pub struct Tools {
    safe_commands: Vec<SafeCommand>,
    /// Wren's own secret values, blanked out of everything the tools return.
    secrets: Vec<String>,
}

/// One line of the safe list, split into words.
#[derive(Debug, PartialEq)]
struct SafeCommand {
    words: Vec<String>,
    /// Written as `=command`: no further arguments are allowed.
    exact: bool,
}

impl Tools {
    /// Loads the safe list. A missing file means no command is allowed.
    pub fn load(safe_list: &Path, secrets: Vec<String>) -> Self {
        let text = std::fs::read_to_string(safe_list).unwrap_or_default();
        Self {
            safe_commands: parse_safe_list(&text),
            secrets,
        }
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
                        "command": {"type": "string", "description": "For example: df -h"}
                    },
                    "required": ["command"]
                }),
            ),
            ToolSpec::function(
                "read_file",
                "Read a text file on the server.",
                json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "Absolute path of the file"}
                    },
                    "required": ["path"]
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

    /// Runs one tool call. Failures come back as text for the model to read.
    pub fn run(&self, name: &str, arguments: &str) -> String {
        let result = match name {
            "shell" => string_argument(arguments, "command").and_then(|c| self.shell(&c)),
            "read_file" => string_argument(arguments, "path").and_then(|p| read_file(&p)),
            other => Err(format!("unknown tool '{other}'")),
        };
        match result {
            Ok(output) => truncate(&self.redact(output), MAX_OUTPUT_CHARS),
            Err(error) => format!("error: {error}"),
        }
    }

    fn redact(&self, output: String) -> String {
        self.secrets.iter().fold(output, |text, secret| {
            text.replace(secret.as_str(), "[redacted]")
        })
    }

    fn shell(&self, command: &str) -> Result<String, String> {
        if command.contains(SHELL_SYNTAX) {
            return Err(
                "shell syntax is not available; give one plain command with its arguments"
                    .to_owned(),
            );
        }
        let words: Vec<&str> = command.split_whitespace().collect();
        if !self.is_safe(&words) {
            return Err(format!(
                "'{command}' is not on the owner's safe list, so it was not run"
            ));
        }
        run_command(&words)
    }

    fn is_safe(&self, words: &[&str]) -> bool {
        !words.is_empty()
            && self.safe_commands.iter().any(|safe| {
                let length_fits = if safe.exact {
                    safe.words.len() == words.len()
                } else {
                    safe.words.len() <= words.len()
                };
                length_fits && safe.words.iter().zip(words).all(|(a, b)| a == b)
            })
    }
}

/// One command prefix per line, or `=command` to allow exactly that command.
/// Blank lines and `#` comments are skipped.
fn parse_safe_list(text: &str) -> Vec<SafeCommand> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let (exact, command) = match line.strip_prefix('=') {
                Some(command) => (true, command),
                None => (false, line),
            };
            SafeCommand {
                words: command.split_whitespace().map(str::to_owned).collect(),
                exact,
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

fn run_command(words: &[&str]) -> Result<String, String> {
    let mut command = Command::new(words[0]);
    for name in SECRET_ENV {
        command.env_remove(name);
    }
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

    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(25)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(error) => return Err(format!("could not wait for the command: {error}")),
        }
    };

    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();

    let header = match status {
        Some(status) => match status.code() {
            Some(code) => format!("exit code: {code}"),
            None => "ended by a signal".to_owned(),
        },
        None => format!("killed after {} seconds", COMMAND_TIMEOUT.as_secs()),
    };
    let mut output = format!("{header}\n{stdout}");
    if !stderr.trim().is_empty() {
        output.push_str("\nstderr:\n");
        output.push_str(&stderr);
    }
    Ok(output)
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe
                .by_ref()
                .take(MAX_COMMAND_BYTES)
                .read_to_end(&mut bytes);
            // Keep reading, so the command is not stuck on a full pipe.
            let _ = std::io::copy(&mut pipe, &mut std::io::sink());
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

fn read_file(path: &str) -> Result<String, String> {
    let path = Path::new(path);
    // Check where a symlink leads as well as the name that was asked for.
    let real_path = path.canonicalize();
    if is_secret_file(path) || real_path.is_ok_and(|real| is_secret_file(&real)) {
        return Err(format!(
            "'{}' looks like a secret or key file, so it was not read",
            path.display()
        ));
    }
    // Opening a pipe or a device could block the worker forever.
    if std::fs::metadata(path).is_ok_and(|found| !found.is_file()) {
        return Err(format!("'{}' is not a regular file", path.display()));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| format!("could not open '{}': {error}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("could not read '{}': {error}", path.display()))?;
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
    use super::{Tools, is_secret_file, parse_safe_list};
    use std::path::Path;

    fn tools(safe_list: &str) -> Tools {
        Tools {
            safe_commands: parse_safe_list(safe_list),
            secrets: vec!["s3cret-key".to_owned()],
        }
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
        std::fs::write(&path, "key: s3cret-key!").expect("write");
        let arguments = serde_json::json!({ "path": path }).to_string();
        let output = tools("").run("read_file", &arguments);
        std::fs::remove_file(&path).expect("clean up");
        assert_eq!(output, "key: [redacted]!");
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
    fn a_listed_prefix_allows_extra_arguments() {
        let tools = tools("git status\ndf");
        assert!(tools.is_safe(&["git", "status", "--short"]));
        assert!(tools.is_safe(&["df", "-h"]));
        assert!(!tools.is_safe(&["git", "push"]));
        assert!(!tools.is_safe(&["git"]));
        assert!(!tools.is_safe(&[]));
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

        let output = tools("").run("read_file", r#"{"path":"/home/me/.ssh/config"}"#);
        assert!(output.contains("was not read"), "{output}");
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
