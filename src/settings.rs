//! Wren's settings: `WREN_*` environment variables, or lines in
//! `<data>/wren.env`, which `wren ui` writes. The environment wins.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    /// Shown masked.
    Secret,
    /// A Telegram user ID.
    Id,
    Count,
    Dollars,
    /// When something runs, or `off`.
    Schedule,
}

/// One setting the owner can change in `wren ui`.
pub struct Field {
    pub name: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    /// Shown while the setting is empty.
    pub placeholder: &'static str,
    pub help: &'static str,
}

const fn field(
    name: &'static str,
    label: &'static str,
    kind: Kind,
    placeholder: &'static str,
    help: &'static str,
) -> Field {
    Field {
        name,
        label,
        kind,
        placeholder,
        help,
    }
}

pub const FIELDS: [Field; 15] = [
    field(
        "WREN_API_KEY",
        "API key",
        Kind::Secret,
        "required",
        "Key for the model provider. OpenRouter: openrouter.ai/keys.",
    ),
    field(
        "WREN_MODEL",
        "Model",
        Kind::Text,
        "required",
        "The model name exactly as the provider spells it. It must support tool calls.",
    ),
    field(
        "WREN_API_BASE",
        "API address",
        Kind::Text,
        "https://openrouter.ai/api/v1",
        "Any OpenAI-compatible API. Leave empty for OpenRouter.",
    ),
    field(
        "WREN_TELEGRAM_TOKEN",
        "Telegram bot token",
        Kind::Secret,
        "optional",
        "From @BotFather. Leave both Telegram settings empty to go without the bot.",
    ),
    field(
        "WREN_TELEGRAM_OWNER_ID",
        "Telegram user ID",
        Kind::Id,
        "optional",
        "Your numeric ID, the only person she answers. Not your @username.",
    ),
    field(
        "WREN_MAX_TURNS",
        "Question: calls",
        Kind::Count,
        "12",
        "She answers with what she has after this many model calls.",
    ),
    field(
        "WREN_MAX_SECONDS",
        "Question: seconds",
        Kind::Count,
        "120",
        "She answers with what she has after this many seconds.",
    ),
    field(
        "WREN_MAX_COST_USD",
        "Question: dollars",
        Kind::Dollars,
        "0.25",
        "She answers with what she has at this cost, when the provider reports costs.",
    ),
    field(
        "WREN_INVESTIGATE_MAX_TURNS",
        "Investigation: calls",
        Kind::Count,
        "100",
        "She writes the report after this many model calls.",
    ),
    field(
        "WREN_INVESTIGATE_MAX_SECONDS",
        "Investigation: seconds",
        Kind::Count,
        "3600",
        "She writes the report after this many seconds of work. 3600 is an hour.",
    ),
    field(
        "WREN_INVESTIGATE_MAX_COST_USD",
        "Investigation: dollars",
        Kind::Dollars,
        "2.00",
        "She writes the report at this cost, when the provider reports costs.",
    ),
    field(
        crate::spending::DAILY,
        "All jobs: dollars a day",
        Kind::Dollars,
        "5.00",
        "She pauses until tomorrow at this cost, when the provider reports costs.",
    ),
    field(
        crate::spending::MONTHLY,
        "All jobs: dollars a month",
        Kind::Dollars,
        "30.00",
        "She pauses until next month at this cost, when the provider reports costs.",
    ),
    field(
        "WREN_REVIEW",
        "Server review",
        Kind::Schedule,
        crate::review::DEFAULT_SCHEDULE,
        "When she looks for things to improve: cron (0 9 * * 1 is Monday 09:00), or off.",
    ),
    field(
        crate::heartbeat::SETTING,
        "Heartbeat address",
        Kind::Secret,
        "optional",
        "From a monitor such as healthchecks.io, which tells you when she goes silent.",
    ),
];

pub fn file_path(data_dir: &Path) -> PathBuf {
    data_dir.join("wren.env")
}

/// The value from the environment only. Blank counts as not set.
pub fn from_environment(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

pub fn get(name: &str) -> Option<String> {
    from_environment(name).or_else(|| load(&file_path(&crate::data_dir())).remove(name))
}

pub fn required(name: &str) -> Result<String, String> {
    get(name).ok_or_else(|| format!("{name} is not set"))
}

pub fn number<T: FromStr>(name: &str, default: T) -> Result<T, String> {
    match get(name) {
        Some(value) => value
            .parse()
            .map_err(|_| format!("{name} is not a valid number: '{value}'")),
        None => Ok(default),
    }
}

/// Reads a settings file. A missing file has no settings.
pub fn load(path: &Path) -> BTreeMap<String, String> {
    parse(&std::fs::read_to_string(path).unwrap_or_default())
}

fn parse(text: &str) -> BTreeMap<String, String> {
    text.lines()
        .filter_map(|line| line.trim().split_once('='))
        .filter(|(name, _)| !name.starts_with('#'))
        .map(|(name, value)| {
            let value = value.trim();
            let unquoted = ['"', '\'']
                .iter()
                .find_map(|quote| value.strip_prefix(*quote)?.strip_suffix(*quote));
            (
                name.trim().to_owned(),
                unquoted.unwrap_or(value).trim().to_owned(),
            )
        })
        .filter(|(_, value)| !value.is_empty())
        .collect()
}

/// Checks everything the daemon would refuse to start with.
pub fn check(values: &BTreeMap<String, String>) -> Result<(), String> {
    for field in &FIELDS {
        let Some(value) = values.get(field.name) else {
            continue;
        };
        let problem = match field.kind {
            Kind::Text | Kind::Secret if value.chars().any(char::is_whitespace) => {
                "cannot contain spaces"
            }
            Kind::Id if value.parse::<i64>().is_err() => "must be a number",
            Kind::Count if !value.parse::<u32>().is_ok_and(|number| number > 0) => {
                "must be a whole number above 0"
            }
            Kind::Dollars
                if !value
                    .parse::<f64>()
                    .is_ok_and(|number| number.is_finite() && number > 0.0) =>
            {
                "must be a number above 0"
            }
            Kind::Schedule if crate::review::parse_schedule(value).is_err() => {
                "must be off, or a schedule such as 0 9 * * 1"
            }
            _ => continue,
        };
        return Err(format!("{} {problem}", field.label));
    }
    if !values.contains_key("WREN_API_KEY") || !values.contains_key("WREN_MODEL") {
        return Err("The API key and the model are both needed".to_owned());
    }
    if values.contains_key("WREN_TELEGRAM_TOKEN") != values.contains_key("WREN_TELEGRAM_OWNER_ID") {
        return Err("Telegram needs both the bot token and your user ID, or neither".to_owned());
    }
    Ok(())
}

/// The lines of a settings file for names that are not in `FIELDS`, which the
/// owner put there by hand.
fn unknown_lines(text: &str) -> Vec<&str> {
    text.lines()
        .filter(|line| {
            let name = line.trim().split_once('=').map(|(name, _)| name.trim());
            name.is_some_and(|name| {
                !name.starts_with('#') && FIELDS.iter().all(|field| field.name != name)
            })
        })
        .collect()
}

/// Replaces the settings file, readable by its owner only. Lines with settings
/// that `wren ui` does not know stay as they are.
pub fn save(path: &Path, values: &BTreeMap<String, String>) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("could not write '{}': {error}", path.display());

    let old = match std::fs::read_to_string(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(failed(error)),
        old => old.unwrap_or_default(),
    };

    // Written beside the real file first, so a crash cannot leave half of it.
    // It keeps the .env ending, which `read_file` refuses to open.
    let new = path.with_file_name("new.wren.env");
    let _ = std::fs::remove_file(&new);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);

    let mut file = options.open(&new).map_err(failed)?;
    writeln!(file, "# Written by `wren ui`. Holds secrets.").map_err(failed)?;
    for (name, value) in values {
        writeln!(file, "{name}={value}").map_err(failed)?;
    }
    for line in unknown_lines(&old) {
        writeln!(file, "{line}").map_err(failed)?;
    }
    file.sync_all().map_err(failed)?;
    drop(file);
    std::fs::rename(&new, path).map_err(failed)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{check, load, parse, save};

    fn values(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn reads_the_usual_env_file_forms() {
        let parsed = parse("# A=no\n\nWREN_API_KEY = a=b \nWREN_MODEL=\"x/y\"\nEMPTY=\nnonsense");
        assert_eq!(
            parsed,
            values(&[("WREN_API_KEY", "a=b"), ("WREN_MODEL", "x/y")])
        );
    }

    #[test]
    fn saved_settings_are_read_back_and_replace_the_old_ones() {
        let dir = std::env::temp_dir().join(format!("wren-settings-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create");
        let path = dir.join("wren.env");
        let wanted = values(&[("WREN_API_KEY", "k"), ("WREN_MODEL", "m")]);
        save(&path, &values(&[("WREN_MAX_TURNS", "3")])).expect("save");
        save(&path, &wanted).expect("save again");
        assert_eq!(load(&path), wanted);
        assert_eq!(std::fs::read_dir(&dir).expect("list").count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn settings_added_by_hand_survive_saving() {
        let dir = std::env::temp_dir().join(format!("wren-by-hand-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create");
        let path = dir.join("wren.env");
        let by_hand = "WREN_TELEGRAM_API_BASE = \"http://x\"";
        let text = format!("# mine\nWREN_MODEL=old\n#OFF=1\n{by_hand}\n");
        std::fs::write(&path, text).expect("write");
        for model in ["m", "n"] {
            save(&path, &values(&[("WREN_MODEL", model)])).expect("save");
            let text = std::fs::read_to_string(&path).expect("read");
            assert_eq!(text.matches(by_hand).count(), 1, "{text}");
            assert_eq!(load(&path)["WREN_MODEL"], model);
        }
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn mistakes_are_caught_before_saving() {
        let good = [("WREN_API_KEY", "k"), ("WREN_MODEL", "m")];
        assert_eq!(check(&values(&good)), Ok(()));
        assert!(check(&values(&good[..1])).is_err());
        for bad in [
            ("WREN_MAX_TURNS", "0"),
            ("WREN_MAX_SECONDS", "2.5"),
            ("WREN_MAX_COST_USD", "inf"),
            ("WREN_DAILY_LIMIT_USD", "0"),
            ("WREN_API_BASE", "http://a b"),
            ("WREN_TELEGRAM_TOKEN", "alone"),
            ("WREN_TELEGRAM_OWNER_ID", "@me"),
        ] {
            assert!(
                check(&values(&[good[0], good[1], bad])).is_err(),
                "{bad:?} should be refused"
            );
        }
    }
}
