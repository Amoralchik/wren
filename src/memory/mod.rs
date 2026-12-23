//! Memory: two short markdown files about the owner and the environment, and
//! a journal with one line per finished job.
//!
//! She only ever suggests changes; see `suggestions`.

use std::path::{Path, PathBuf};

use crate::agent::truncate;
use crate::jobs::queue::Job;
use crate::jobs::worker::append;

/// A full file has to be tidied up before it can grow.
const MAX_LINES: usize = 200;
const MAX_LINE_CHARS: usize = 300;
/// A suggestion should be easy to judge on a phone.
const MAX_CHANGES: usize = 6;
/// Keeps a file the owner filled by hand from crowding out everything else.
const MAX_PROMPT_CHARS: usize = 16_000;
const JOURNAL_CHARS: usize = 160;
const JOURNAL_MATCHES: usize = 30;
/// The most a review gets to read.
const JOURNAL_LINES: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum File {
    User,
    Environment,
}

impl File {
    pub const ALL: [Self; 2] = [Self::User, Self::Environment];

    pub fn name(self) -> &'static str {
        match self {
            Self::User => "user.md",
            Self::Environment => "environment.md",
        }
    }

    pub fn about(self) -> &'static str {
        match self {
            Self::User => "you",
            Self::Environment => "the server",
        }
    }

    pub fn path(self, data_dir: &Path) -> PathBuf {
        folder(data_dir).join(self.name())
    }

    pub fn load(self, data_dir: &Path) -> String {
        std::fs::read_to_string(self.path(data_dir)).unwrap_or_default()
    }

    /// The file a line of the model's answer names, if it names one.
    fn named_in(line: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|file| line.contains(file.name()))
    }
}

pub fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("memory")
}

/// Both files, for the system prompt. Empty when she knows nothing yet.
pub fn for_prompt(data_dir: &Path) -> String {
    let mut text = String::new();
    for (file, title) in [
        (File::User, "What you remember about the owner"),
        (File::Environment, "What you remember about this server"),
    ] {
        let facts = file.load(data_dir);
        if !facts.trim().is_empty() {
            let facts = truncate(facts.trim(), MAX_PROMPT_CHARS);
            text.push_str("\n\n");
            text.push_str(title);
            text.push_str(":\n");
            text.push_str(&facts);
        }
    }
    text
}

/// Reads the model's suggestions: a file name on a line, then its changes.
/// Everything else, such as `NONE`, is skipped.
pub fn read_suggestions(answer: &str) -> Vec<(File, String)> {
    let mut found: Vec<(File, String)> = Vec::new();
    let mut file = None;
    for line in answer.lines().map(str::trim) {
        // Also catches the "--- user.md" of a real diff.
        let is_header = !line.starts_with(['+', '-']) || line[1..].starts_with(['+', '-']);
        if is_header {
            file = File::named_in(line).or(file);
            continue;
        }
        let (sign, fact) = line.split_at(1);
        let (Some(file), fact) = (file, bare(fact)) else {
            continue;
        };
        if fact.is_empty() {
            continue;
        }
        let change = format!("{sign} {fact}");
        match found.iter_mut().find(|(known, _)| *known == file) {
            Some((_, changes)) => {
                changes.push('\n');
                changes.push_str(&change);
            }
            None => found.push((file, change)),
        }
    }
    found
}

/// A fact without its list marker.
fn bare(line: &str) -> &str {
    line.trim()
        .trim_start_matches(['-', '*', '•', '+'])
        .trim_start()
}

/// Whether a change is in the text already.
pub fn has(text: &str, change: &str) -> bool {
    change.lines().all(|line| {
        let (sign, fact) = line.split_at_checked(2).unwrap_or((line, ""));
        let there = text.lines().any(|line| bare(line) == bare(fact));
        there == (sign == "+ ")
    })
}

/// Applies a change to a file's text, or says why it cannot.
pub fn apply(text: &str, change: &str) -> Result<String, String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let before = lines.clone();
    let mut place = None;
    if change.lines().count() > MAX_CHANGES {
        return Err(format!("more than {MAX_CHANGES} changes at once"));
    }
    for old in change.lines().filter_map(|line| line.strip_prefix("- ")) {
        let index = lines
            .iter()
            .position(|line| bare(line) == bare(old))
            .ok_or_else(|| format!("there is no line '{old}' any more"))?;
        lines.remove(index);
        place = place.or(Some(index));
    }
    for new in change.lines().filter_map(|line| line.strip_prefix("+ ")) {
        if new.chars().count() > MAX_LINE_CHARS {
            return Err(format!("a line is longer than {MAX_LINE_CHARS} characters"));
        }
        if looks_secret(new) {
            return Err("a line looks like it holds a password or a key".to_owned());
        }
        if lines.iter().any(|line| bare(line) == new) {
            continue;
        }
        // A new line takes the place of the one it replaces.
        let index = place.unwrap_or(lines.len()).min(lines.len());
        lines.insert(index, format!("- {new}"));
        place = place.map(|_| index + 1);
    }
    if lines == before {
        return Err("it changes nothing".to_owned());
    }
    if lines.len() > MAX_LINES && lines.len() > before.len() {
        return Err(format!("the file is full ({MAX_LINES} lines)"));
    }
    Ok(lines.join("\n") + "\n")
}

/// Whether a text seems to hold a password, a key or a token. Rather too
/// careful: a fact that is refused can still be added by hand.
pub fn looks_secret(text: &str) -> bool {
    let lower = text.to_lowercase();
    let named = [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "api key",
    ]
    .iter()
    .filter_map(|word| lower.split_once(word))
    .any(|(_, rest)| {
        let rest = rest.trim_start_matches(['`', '"', '\'']).trim_start();
        rest.starts_with([':', '=']) || rest.starts_with("is ")
    });
    let long_code = text
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .any(|word| {
            word.len() >= 20
                && word.contains(|c: char| c.is_ascii_digit())
                && word.contains(|c: char| c.is_ascii_alphabetic())
        });
    named || long_code || text.contains("PRIVATE KEY")
}

/// Adds the line of a finished job to this month's journal.
pub fn journal(data_dir: &Path, job: &Job) -> Result<(), String> {
    let short = |text: &str| {
        let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if looks_secret(&line) {
            return "[left out: it looked like it held a secret]".to_owned();
        }
        let kept: String = line.chars().take(JOURNAL_CHARS).collect();
        if kept.len() < line.len() {
            kept + "..."
        } else {
            kept
        }
    };
    let finished = job.finished_at.as_deref().unwrap_or(&job.created_at);
    let (day, month) = (finished.get(..10), finished.get(..7));
    let line = format!(
        "- {} job {}: {} -> {}",
        day.unwrap_or(finished),
        job.id,
        short(&job.request),
        short(job.answer.as_deref().unwrap_or("no answer"))
    );
    let path = folder(data_dir)
        .join("journal")
        .join(format!("{}.md", month.unwrap_or("undated")));
    append(&path, &line).map_err(|error| format!("could not write the journal: {error}"))
}

/// The journal from this day on, such as `2026-12-23`, oldest line first.
pub fn journal_since(data_dir: &Path, day: &str) -> String {
    let mut text = String::new();
    // A week touches two months at most.
    for month in months(data_dir).iter().rev().take(2).rev() {
        text.push_str(&std::fs::read_to_string(month).unwrap_or_default());
    }
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| line.get(2..12).is_some_and(|date| date >= day))
        .collect();
    lines[lines.len().saturating_sub(JOURNAL_LINES)..].join("\n")
}

/// The journal's files, oldest first.
fn months(data_dir: &Path) -> Vec<PathBuf> {
    let mut months: Vec<PathBuf> = std::fs::read_dir(folder(data_dir).join("journal"))
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    months.sort();
    months
}

/// The newest journal lines that contain every one of the words.
pub fn search_journal(data_dir: &Path, words: &str) -> String {
    let words: Vec<String> = words.split_whitespace().map(str::to_lowercase).collect();
    let mut found = Vec::new();
    for month in months(data_dir).iter().rev() {
        let text = std::fs::read_to_string(month).unwrap_or_default();
        found.extend(
            text.lines()
                .rev()
                .filter(|line| {
                    let line = line.to_lowercase();
                    words.iter().all(|word| line.contains(word))
                })
                .map(str::to_owned),
        );
        if found.len() >= JOURNAL_MATCHES {
            break;
        }
    }
    found.truncate(JOURNAL_MATCHES);
    if found.is_empty() {
        "no earlier job matches".to_owned()
    } else {
        found.join("\n")
    }
}

/// Both files, for the owner.
pub fn overview(data_dir: &Path) -> String {
    let parts: Vec<String> = File::ALL
        .into_iter()
        .map(|file| {
            let facts = file.load(data_dir);
            let facts = match facts.trim() {
                "" => "nothing yet",
                facts => facts,
            };
            format!("About {} ({}):\n{facts}", file.about(), file.name())
        })
        .collect();
    parts.join("\n\n")
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{
        File, apply, journal, journal_since, looks_secret, read_suggestions, search_journal,
    };
    use crate::jobs::queue::Kind;
    use crate::jobs::queue::tests::{memory_queue, outcome};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wren-memory-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create");
        dir
    }

    #[test]
    fn reads_what_the_model_suggests() {
        assert!(read_suggestions("NONE").is_empty());
        assert!(read_suggestions("+ a fact without a file").is_empty());
        let answer = "Here you go:\n```diff\n--- user.md\n+++ user.md\n- - Lives in Shelbyville\n\
            + Lives in Springfield\n```\n**environment.md**\n+ * nginx serves /srv/www\n+\n";
        assert_eq!(
            read_suggestions(answer),
            [
                (
                    File::User,
                    "- Lives in Shelbyville\n+ Lives in Springfield".to_owned()
                ),
                (File::Environment, "+ nginx serves /srv/www".to_owned()),
            ]
        );
    }

    #[test]
    fn changes_keep_the_rest_of_the_file() {
        let text = "# Me\n- Lives in Shelbyville\n- Likes short answers\n";
        assert_eq!(
            apply(
                text,
                "- Lives in Shelbyville\n+ Lives in Springfield\n+ Speaks French"
            )
            .as_deref(),
            Ok("# Me\n- Lives in Springfield\n- Speaks French\n- Likes short answers\n")
        );
        assert_eq!(apply("", "+ One").as_deref(), Ok("- One\n"));
        assert_eq!(
            apply(text, "- Likes short answers").as_deref(),
            Ok("# Me\n- Lives in Shelbyville\n")
        );
    }

    #[test]
    fn changes_that_cannot_be_right_are_refused() {
        let text = "- Lives in Shelbyville\n";
        assert!(apply(text, "- Lives in Paris").is_err());
        assert!(apply(text, "+ Lives in Shelbyville").is_err());
        assert!(apply(text, "+ The database password is hunter2").is_err());
        assert!(apply(text, &format!("+ {}", "x".repeat(301))).is_err());
        assert!(apply(text, "+ 1\n+ 2\n+ 3\n+ 4\n+ 5\n+ 6\n+ 7").is_err());

        let full = "- fact\n".repeat(200);
        assert!(apply(&full, "+ one more").is_err());
        assert!(apply(&full, "- fact\n+ one instead").is_ok());
    }

    #[test]
    fn recognises_secrets() {
        for secret in [
            "Token: abc",
            "the API key = x",
            "uses sk-or-v1-0000aaaa1111bbbb2222",
            "-----BEGIN PRIVATE KEY-----",
        ] {
            assert!(looks_secret(secret), "{secret}");
        }
        for fine in [
            "Passwords are kept in Bitwarden",
            "Deploys with /srv/app/scripts/deploy-production.sh",
            "The backup runs daily at 03:00",
        ] {
            assert!(!looks_secret(fine), "{fine}");
        }
    }

    #[test]
    fn the_journal_can_be_searched() {
        let (queue, dir) = (memory_queue(), temp_dir("journal"));
        assert_eq!(search_journal(&dir, "disk"), "no earlier job matches");
        for (request, answer) in [
            ("how full is\nthe disk?", "40% full"),
            ("my password is hunter2", "ok"),
            ("Disk again?", "41% full"),
        ] {
            let id = queue.enqueue(request, Kind::Ask).expect("enqueue");
            queue.finish(id, &outcome(answer)).expect("finish");
            let job = queue.get(id).expect("get").expect("the job");
            journal(&dir, &job).expect("writes");
        }
        let found = search_journal(&dir, "disk full");
        let lines: Vec<&str> = found.lines().collect();
        assert_eq!(lines.len(), 2, "{found}");
        assert!(lines[0].ends_with("job 3: Disk again? -> 41% full"));
        assert!(lines[1].ends_with("job 1: how full is the disk? -> 40% full"));
        assert!(!search_journal(&dir, "").contains("hunter2"));
        assert_eq!(journal_since(&dir, "2000-01-01").lines().count(), 3);
        assert_eq!(journal_since(&dir, "9999-01-01"), "");
        std::fs::remove_dir_all(&dir).expect("clean up");
    }
}
