//! Blanks out what looks like a password or a key, before a tool result
//! reaches the model provider or a log.
//!
//! It knows the common forms only: `name = value`, keys of well-known
//! services, passwords in URLs, and private keys. The folders she may read
//! and the names of secret files are the first line of defence, not this.

pub const REDACTED: &str = "[redacted]";

/// A name that ends in one of these holds a secret: `DB_PASSWORD`, `apiKey`.
/// `max_tokens` and `password_file` do not end in one.
const NAMES: &[&str] = &[
    "password",
    "passwd",
    "passphrase",
    "pwd",
    "_pass",
    "secret",
    "token",
    "apikey",
    "api_key",
    "api-key",
    "access_key",
    "access-key",
    "accesskey",
    "secret_key",
    "secret-key",
    "secretkey",
    "private_key",
    "private-key",
    "privatekey",
    "auth_key",
    "app_key",
    "encryption_key",
    "signing_key",
    "master_key",
    "credentials",
];

/// Settings that are followed by their value without a sign in between.
const DIRECTIVES: &[&str] = &["requirepass", "masterauth"];

/// How keys of well-known services start, and how much must follow.
const KEY_STARTS: &[(&str, usize)] = &[
    ("sk-", 16),
    ("sk_live_", 10),
    ("rk_live_", 10),
    ("whsec_", 16),
    ("ghp_", 20),
    ("gho_", 20),
    ("ghu_", 20),
    ("ghs_", 20),
    ("ghr_", 20),
    ("github_pat_", 20),
    ("glpat-", 16),
    ("npm_", 30),
    ("hf_", 20),
    ("xoxb-", 10),
    ("xoxp-", 10),
    ("xoxa-", 10),
    ("xapp-", 10),
    ("AKIA", 16),
    ("ASIA", 16),
    ("AIza", 30),
    // The start of every signed web token (JWT).
    ("eyJ", 30),
];

pub fn redact(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut in_private_key = false;
    for line in text.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        let ending = &line[bare.len()..];
        if in_private_key {
            // Without an end in sight, all the rest counts as the key.
            in_private_key = !bare.contains("-----END");
            continue;
        }
        if let Some(start) = bare.find("-----BEGIN").filter(|start| {
            let rest = &bare[*start..];
            rest.contains("PRIVATE KEY")
        }) {
            result.push_str(&bare[..start]);
            result.push_str(REDACTED);
            result.push_str(ending);
            in_private_key = !bare[start..].contains("-----END");
            continue;
        }
        result.push_str(&known_keys(&url_passwords(&named_values(bare))));
        result.push_str(ending);
    }
    result
}

/// `password = x`, `"token": "x"`, `--password x`, `Authorization: Bearer x`.
fn named_values(line: &str) -> String {
    let mut result = String::new();
    let mut rest = line;
    let mut at_start = true;
    while let Some((start, end)) = next_value(rest, at_start) {
        result.push_str(&rest[..start]);
        result.push_str(REDACTED);
        rest = &rest[end..];
        at_start = false;
    }
    result + rest
}

/// Where the first secret value in the text starts and ends.
fn next_value(text: &str, at_start: bool) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some((start, end)) = next_word(text, from) {
        from = end;
        let word = text[start..end].to_ascii_lowercase();
        let after = &text[end..];
        let value = if word == "bearer" || word == "basic" {
            // Prose has these words too, but no long code after them.
            let value = end + spaces(after);
            let length = until(&text[value..], char::is_whitespace);
            if length < 16 || value == end {
                continue;
            }
            value
        } else if DIRECTIVES.contains(&word.as_str()) {
            end + spaces(after)
        } else if NAMES.iter().any(|name| word.ends_with(name)) {
            let is_flag = word.starts_with("--");
            match after_sign(after, text[..start].chars().next_back()) {
                Some(length) => end + length,
                None if is_flag => end + spaces(after),
                None => continue,
            }
        } else {
            continue;
        };
        // Only a line that is nothing but this setting can have spaces in it.
        let before = text[..start].trim_start_matches("export ").trim();
        let whole_line = at_start && before.chars().all(|c| "-\"'".contains(c));
        let (start, end) = value_range(text, value, whole_line);
        let found = &text[start..end];
        let is_reference = found.starts_with("${") && found.ends_with('}');
        if found.is_empty() || is_reference || found == REDACTED {
            continue;
        }
        return Some((start, end));
    }
    None
}

/// The next run of characters a name can have.
fn next_word(text: &str, from: usize) -> Option<(usize, usize)> {
    let is_part = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let start = from + text[from..].find(is_part)?;
    Some((start, start + until(&text[start..], |c| !is_part(c))))
}

/// The length of the sign between a name and its value, spaces included.
fn after_sign(after: &str, before: Option<char>) -> Option<usize> {
    let quoted = after.starts_with(['"', '\'']);
    let sign = usize::from(quoted);
    let sign = sign + spaces(&after[sign..]);
    let signs = match after[sign..].chars().next()? {
        ':' | '=' => until(&after[sign..], |c| !matches!(c, ':' | '=' | '>')),
        // As in `<password>x</password>`.
        '>' if before == Some('<') => 1,
        // As in `define('DB_PASSWORD', 'x')`.
        ',' if quoted => 1,
        _ => return None,
    };
    let value = sign + signs;
    Some(value + spaces(&after[value..]))
}

/// The value that starts here, without its quotes.
fn value_range(text: &str, start: usize, whole_line: bool) -> (usize, usize) {
    let rest = &text[start..];
    if let Some(quote) = rest.chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let inside = &rest[1..];
        let mut escaped = false;
        let length = until(inside, |c| {
            let ends = c == quote && !escaped;
            escaped = c == '\\' && !escaped;
            ends
        });
        return (start + 1, start + 1 + length);
    }
    let length = if whole_line {
        rest.trim_end().len()
    } else {
        // "Authorization: Bearer x" is caught by its own rule.
        until(rest, |c| c.is_whitespace() || c == '<')
    };
    (start, start + length)
}

/// `postgres://user:password@host`.
fn url_passwords(line: &str) -> String {
    let mut result = String::new();
    let mut rest = line;
    while let Some(scheme) = rest.find("://") {
        let start = scheme + 3;
        let host = &rest[start..];
        let length = until(host, |c| {
            c.is_whitespace() || matches!(c, '/' | '"' | '\'' | '<' | '>')
        });
        let password = host[..length]
            .rfind('@')
            .and_then(|at| Some((host[..at].find(':')? + 1, at)))
            .filter(|(from, to)| from < to);
        if let Some((from, to)) = password {
            result.push_str(&rest[..start + from]);
            result.push_str(REDACTED);
            rest = &rest[start + to..];
        } else {
            result.push_str(&rest[..start]);
            rest = host;
        }
    }
    result + rest
}

/// Keys that can be told by their looks alone.
fn known_keys(line: &str) -> String {
    let mut result = String::new();
    let mut done = 0;
    let mut from = 0;
    while let Some((start, end)) = next_word(line, from) {
        from = end;
        let word = &line[start..end];
        let known = KEY_STARTS
            .iter()
            .any(|(key, more)| word.starts_with(key) && word.len() >= key.len() + more);
        // A Telegram bot token: digits, a colon and 35 characters.
        let is_bot = word.len() == 35
            && line[..start].strip_suffix(':').is_some_and(|before| {
                let digits = before.chars().rev().take_while(char::is_ascii_digit);
                digits.count() >= 8
            });
        if !known && !is_bot {
            continue;
        }
        // The other parts of a web token hang on with dots.
        let end = end
            + until(&line[end..], |c| {
                !(c.is_ascii_alphanumeric() || "._-".contains(c))
            });
        result.push_str(&line[done..start]);
        result.push_str(REDACTED);
        done = end;
        from = end;
    }
    result + &line[done..]
}

fn spaces(text: &str) -> usize {
    until(text, |c| c != ' ' && c != '\t')
}

/// How much of the text comes before the first such character.
fn until(text: &str, stop: impl FnMut(char) -> bool) -> usize {
    text.find(stop).unwrap_or(text.len())
}

#[cfg(test)]
mod tests {
    use super::redact;

    #[test]
    fn values_of_secret_names_are_blanked_out() {
        for (text, expected) in [
            ("DB_PASSWORD=hunter2", "DB_PASSWORD=[redacted]"),
            ("export API_KEY=abc", "export API_KEY=[redacted]"),
            (
                "password: two words\r\nport: 1",
                "password: [redacted]\r\nport: 1",
            ),
            (
                r#"{"apiKey": "a\"b", "n": 1}"#,
                r#"{"apiKey": "[redacted]", "n": 1}"#,
            ),
            ("'token' => 'x',", "'token' => '[redacted]',"),
            (
                "define('DB_PASSWORD', 'x');",
                "define('DB_PASSWORD', '[redacted]');",
            ),
            ("<password>x</password>", "<password>[redacted]</password>"),
            (
                "login ok password=a b token=c",
                "login ok password=[redacted] b token=[redacted]",
            ),
            (
                "app --password x --port 1",
                "app --password [redacted] --port 1",
            ),
            ("requirepass x", "requirepass [redacted]"),
            (
                "Authorization: Bearer abcdefghij0123456789",
                "Authorization: Bearer [redacted]",
            ),
            (
                "GET /?access_token=x HTTP",
                "GET /?access_token=[redacted] HTTP",
            ),
            ("пароль password=é ok", "пароль password=[redacted] ok"),
        ] {
            assert_eq!(redact(text), expected);
        }
    }

    #[test]
    fn keys_are_known_by_their_looks() {
        // Put together here, so no scanner takes them for real ones.
        let github = format!("ghp_{}", "a1".repeat(18));
        let bot = format!("12345678:{}", "A".repeat(35));
        let jwt = format!("eyJ{}.eyJ{}.sig-1", "a".repeat(30), "b".repeat(30));
        assert_eq!(redact(&format!("use {github}, ok")), "use [redacted], ok");
        assert_eq!(redact(&format!("/bot{bot}/x")), "/bot12345678:[redacted]/x");
        assert_eq!(redact(&format!("got {jwt} here")), "got [redacted] here");
        assert_eq!(
            redact("url postgres://me:p@ss@db/x http://a:80/b"),
            "url postgres://me:[redacted]@db/x http://a:80/b"
        );
    }

    #[test]
    fn private_keys_go_as_a_whole() {
        let key = "a\n-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----\nb\n";
        assert_eq!(redact(key), "a\n[redacted]\nb\n");
        assert_eq!(redact("-----BEGIN PRIVATE KEY-----\nabc"), "[redacted]\n");
        let public = "-----BEGIN CERTIFICATE-----\nabc\n-----END CERTIFICATE-----\n";
        assert_eq!(redact(public), public);
    }

    #[test]
    fn everything_else_stays() {
        for text in [
            "max_tokens: 500",
            "password_file: /etc/app/pw",
            "PasswordAuthentication no",
            "Failed password for root from 10.0.0.1 port 22",
            "password=${DB_PASSWORD}",
            "password=",
            "server_tokens off;",
            "commit 82b9e02c75bb5e379daf70a60675a51f9d0c6392",
            "id 0b8f5c1e-1111-4222-8333-123456789abc",
            "/dev/sda1  40G  16G  40% /",
            "basic setup is done",
            "http://localhost:8080/a@b",
            "",
        ] {
            assert_eq!(redact(text), text);
        }
    }
}
