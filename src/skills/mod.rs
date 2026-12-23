//! Skills: saved steps for tasks that repeat, one `SKILL.md` per task.
//!
//! Every job sees the list of skills, and loads one only when it fits. Like
//! memory, skills change only when the owner approves a suggestion.

use std::path::{Path, PathBuf};

use crate::agent::truncate;
use crate::memory::looks_secret;

/// Short enough to judge on a phone, and to fit in one chat message.
const MAX_CHARS: usize = 3000;
const MAX_LINES: usize = 60;
/// The list is part of every job.
const MAX_SKILLS: usize = 30;
const MAX_WHEN_CHARS: usize = 200;

/// A skill's name and the line that says when to use it.
#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub when: String,
}

pub fn folder(data_dir: &Path) -> PathBuf {
    data_dir.join("skills")
}

pub fn path(data_dir: &Path, name: &str) -> PathBuf {
    folder(data_dir).join(name).join("SKILL.md")
}

/// The text of a skill, or nothing when there is none by that name.
pub fn load(data_dir: &Path, name: &str) -> Option<String> {
    if !is_name(name) {
        return None;
    }
    std::fs::read_to_string(path(data_dir, name)).ok()
}

/// All skills, by name.
pub fn list(data_dir: &Path) -> Vec<Skill> {
    let entries = std::fs::read_dir(folder(data_dir));
    let mut skills: Vec<Skill> = entries
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let text = load(data_dir, &name)?;
            let when = when(&text).unwrap_or("(no 'When:' line)").to_owned();
            Some(Skill { name, when })
        })
        .collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// The list for the system prompt. Empty when there are no skills.
pub fn for_prompt(data_dir: &Path) -> String {
    let skills = list(data_dir);
    if skills.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = skills
        .iter()
        .take(MAX_SKILLS)
        .map(|skill| {
            format!(
                "- {}: {}",
                skill.name,
                truncate(&skill.when, MAX_WHEN_CHARS)
            )
        })
        .collect();
    format!(
        "\n\nSkills, which are saved steps for tasks that came up before. When one fits the job, \
         load it with the `use_skill` tool before you do anything else, and follow it. When a \
         step no longer works, find another way and say so in your answer:\n{}",
        lines.join("\n")
    )
}

/// The list for the owner.
pub fn overview(data_dir: &Path) -> String {
    let skills = list(data_dir);
    if skills.is_empty() {
        return "No skills yet. She suggests one after a task that is likely to come back.".into();
    }
    let lines: Vec<String> = skills
        .iter()
        .map(|skill| format!("{}\n   {}", skill.name, skill.when))
        .collect();
    lines.join("\n")
}

/// Takes the skills out of the model's suggestions, and returns them with
/// what is left. A skill runs from `SKILL <name>` to `END`.
pub fn read_suggestions(answer: &str) -> (Vec<(String, String)>, String) {
    let mut skills: Vec<(String, Vec<&str>)> = Vec::new();
    let mut rest = Vec::new();
    let mut inside = false;
    for line in answer.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["SKILL", name] => {
                skills.push(((*name).to_owned(), Vec::new()));
                inside = true;
            }
            ["END"] => inside = false,
            _ if inside => {
                if let Some((_, lines)) = skills.last_mut() {
                    lines.push(line.trim_end());
                }
            }
            _ => rest.push(line),
        }
    }
    let skills = skills
        .into_iter()
        .map(|(name, lines)| (name, format!("{}\n", lines.join("\n").trim())))
        .collect();
    (skills, rest.join("\n"))
}

/// Says why a skill cannot be saved, if it cannot.
pub fn check(data_dir: &Path, name: &str, text: &str) -> Result<(), String> {
    if !is_name(name) {
        return Err(format!(
            "'{name}' is not a name of small letters and dashes"
        ));
    }
    if when(text).is_none() {
        return Err("it does not say when to use it".to_owned());
    }
    if text.lines().filter(|line| !line.trim().is_empty()).count() < 2 {
        return Err("it has no steps".to_owned());
    }
    if text.chars().count() > MAX_CHARS || text.lines().count() > MAX_LINES {
        return Err(format!(
            "it is longer than {MAX_CHARS} characters or {MAX_LINES} lines"
        ));
    }
    if text.lines().any(looks_secret) {
        return Err("a line looks like it holds a password or a key".to_owned());
    }
    match load(data_dir, name) {
        Some(old) if old == text => Err("it changes nothing".to_owned()),
        None if list(data_dir).len() >= MAX_SKILLS => {
            Err(format!("there are {MAX_SKILLS} skills already"))
        }
        _ => Ok(()),
    }
}

/// The name is also a folder, so nothing else than this gets through.
fn is_name(name: &str) -> bool {
    (2..=40).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn when(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|line| line.trim().strip_prefix("When:"))
        .map(str::trim)
        .filter(|when| !when.is_empty())
}

/// What changed between two texts, one `+` or `-` line per difference.
pub fn diff(old: &str, new: &str) -> String {
    let all = full_diff(old, new);
    let changes: Vec<&str> = all.lines().filter(|line| !line.starts_with(' ')).collect();
    changes.join("\n")
}

/// The same, with the lines that stay, which start with two spaces.
pub fn full_diff(old: &str, new: &str) -> String {
    let (old, new): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    // common[i][j]: how many lines old[i..] and new[j..] have in common.
    let mut common = vec![vec![0_usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            common[i][j] = if old[i] == new[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut changes = Vec::new();
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            changes.push(format!("  {}", old[i]));
            (i, j) = (i + 1, j + 1);
        } else if j == new.len() || (i < old.len() && common[i + 1][j] >= common[i][j + 1]) {
            changes.push(format!("- {}", old[i]));
            i += 1;
        } else {
            changes.push(format!("+ {}", new[j]));
            j += 1;
        }
    }
    changes.join("\n")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{check, diff, for_prompt, list, load, path, read_suggestions};

    const SKILL: &str = "When: the owner asks about the backups\n1. ls /srv/backups\n";

    #[test]
    fn takes_skills_out_of_an_answer() {
        let answer = "user.md\n+ Likes tea\nSKILL check-backups\nWhen: asked\n\n\
            - ls /srv\n  - look at dates\nEND\nenvironment.md\n+ Runs nginx";
        let (skills, rest) = read_suggestions(answer);
        assert_eq!(
            skills,
            [(
                "check-backups".to_owned(),
                "When: asked\n\n- ls /srv\n  - look at dates\n".to_owned()
            )]
        );
        assert_eq!(rest, "user.md\n+ Likes tea\nenvironment.md\n+ Runs nginx");
        assert_eq!(read_suggestions("NONE").0, []);
        // Cut off before the end: the owner still gets to judge it.
        assert_eq!(
            read_suggestions("SKILL ab\nWhen: x\n1. y").0[0].1,
            "When: x\n1. y\n"
        );
    }

    #[test]
    fn only_sound_skills_pass() {
        let nowhere = Path::new("does-not-exist");
        assert_eq!(check(nowhere, "check-backups", SKILL), Ok(()));
        for name in ["", "a", "../etc", "a/b", "Backups", "-x", "a b", "a.b"] {
            assert!(check(nowhere, name, SKILL).is_err(), "{name}");
            assert_eq!(load(nowhere, name), None);
        }
        for text in [
            "1. no when line\n2. here\n",
            "When: no steps\n",
            "When: x\n1. log in, the password is hunter2\n",
            &format!("When: x\n{}", "1. step\n".repeat(60)),
            &format!("When: x\n{}\n", "x ".repeat(1500)),
        ] {
            assert!(check(nowhere, "ab", text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_list_names_every_skill() {
        let dir = std::env::temp_dir().join(format!("wren-skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(for_prompt(&dir), "");
        for name in ["restart-site", "check-backups"] {
            let file = path(&dir, name);
            std::fs::create_dir_all(file.parent().expect("a folder")).expect("create");
            std::fs::write(file, SKILL).expect("write");
        }
        // Its own git repository is not a skill.
        std::fs::create_dir_all(dir.join("skills").join(".git")).expect("create");

        let names: Vec<_> = list(&dir).into_iter().map(|skill| skill.name).collect();
        assert_eq!(names, ["check-backups", "restart-site"]);
        assert!(for_prompt(&dir).ends_with(
            "- check-backups: the owner asks about the backups\n\
             - restart-site: the owner asks about the backups"
        ));
        assert!(check(&dir, "check-backups", SKILL).is_err());
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn differences() {
        assert_eq!(diff("a\nb\nc", "a\nx\nc\nd"), "- b\n+ x\n+ d");
        assert_eq!(diff("a", "a"), "");
        assert_eq!(diff("", "a"), "+ a");
    }
}
