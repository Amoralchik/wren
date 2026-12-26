//! What a job did so far, read from its log, for the owner to watch.

use std::path::Path;

use super::worker;
use crate::agent::tools::{
    DOING, NOTE, PROPOSE_ACCESS, PROPOSE_CHANGE, PROPOSE_TRIGGER, SEARCH_JOURNAL, USE_SKILL,
    string_argument,
};

const MAX_DOING_CHARS: usize = 80;
/// How the log marks a result that it has only the start of.
const CUT: &str = "[truncated to ";

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// In plain words, such as "Checking the disk space".
    pub doing: String,
    /// The command, the path or the words to search for.
    pub what: String,
    /// What came back, in a few words. `None` while it runs.
    pub found: Option<String>,
}

/// The steps of a job, oldest first.
pub fn read(data_dir: &Path, job_id: i64) -> Vec<Step> {
    let log = std::fs::read(worker::log_path(data_dir, job_id)).unwrap_or_default();
    parse(&String::from_utf8_lossy(&log))
}

fn parse(log: &str) -> Vec<Step> {
    let mut steps: Vec<Step> = Vec::new();
    for line in log.lines().filter_map(|line| Some(line.split_once(' ')?.1)) {
        if let Some(call) = line.strip_prefix("tool ") {
            // Cut off by a restart, and now done again.
            if steps.last().is_some_and(|step| step.found.is_none()) {
                steps.pop();
            }
            let (tool, arguments) = call.split_once(' ').unwrap_or((call, ""));
            steps.push(started(tool, arguments));
        } else if let Some(result) = line.strip_prefix("result ")
            && let Some(step) = steps.last_mut()
        {
            step.found = Some(in_short(result));
        }
    }
    steps
}

fn started(tool: &str, arguments: &str) -> Step {
    let argument = |key| string_argument(arguments, key).unwrap_or_default();
    let (fallback, what) = match tool {
        "shell" => ("Running a command", argument("command")),
        "read_file" => ("Reading a file", argument("path")),
        SEARCH_JOURNAL => ("Looking through my journal", argument("words")),
        USE_SKILL => ("Following saved steps", argument("name")),
        NOTE => ("Writing down what I found", String::new()),
        PROPOSE_ACCESS | PROPOSE_CHANGE | PROPOSE_TRIGGER => {
            ("Preparing a suggestion for you", String::new())
        }
        _ => ("Working on it", String::new()),
    };
    let doing: String = one_line(&argument(DOING))
        .trim_end_matches(['.', '…'])
        .chars()
        .take(MAX_DOING_CHARS)
        .collect();
    Step {
        doing: if doing.is_empty() {
            fallback.to_owned()
        } else {
            doing
        },
        what: one_line(&what),
        found: None,
    }
}

/// A result in a few words: the only line it has, or how many there are.
fn in_short(result: &str) -> String {
    // The log keeps a result on one line.
    let mut lines: Vec<&str> = result
        .split("\\n")
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != "exit code: 0")
        .collect();
    let cut = lines.last().is_some_and(|line| line.starts_with(CUT));
    if cut {
        lines.pop();
    }
    match lines.as_slice() {
        [] => "nothing".to_owned(),
        [first, ..] if first.starts_with("exit code: ") || first.starts_with("error: ") => {
            one_line(first)
        }
        [only] => one_line(only),
        lines => format!("{}{} lines", lines.len(), if cut { "+" } else { "" }),
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::{in_short, parse};

    #[test]
    fn steps_are_told_in_plain_words() {
        let log = r#"100 started (attempt 1)
101 tool shell {"command":"df -h","doing":"Checking the disk space."}
101 result exit code: 0\nFilesystem Use%\n/dev/sda1 91%\n
102 tool note {"text":"it is full"}
102 result noted
103 tool read_file {"path":"/etc/fstab"}
104 started (attempt 2)
105 tool read_file {"path":"/etc/fstab"}"#;
        let steps = parse(log);
        let shown: Vec<_> = steps
            .iter()
            .map(|step| (&*step.doing, &*step.what, step.found.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [
                ("Checking the disk space", "df -h", Some("2 lines")),
                ("Writing down what I found", "", Some("noted")),
                ("Reading a file", "/etc/fstab", None),
            ]
        );
        assert_eq!(parse("1 tool shell not json")[0].doing, "Running a command");
    }

    #[test]
    fn results_in_a_few_words() {
        for (result, expected) in [
            (r"exit code: 0\n", "nothing"),
            (r"exit code: 0\n41G  /var/log\n", "41G /var/log"),
            (r"exit code: 1\n\nstderr:\nno such file", "exit code: 1"),
            ("error: not on the list", "error: not on the list"),
            (r"a\nb\nc\n[truncated to 2000 characters]", "3+ lines"),
        ] {
            assert_eq!(in_short(result), expected);
        }
    }
}
