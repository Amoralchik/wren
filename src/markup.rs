//! The little Markdown that her answers use, for places that show it.
//!
//! Links are left as they are written, so the owner always sees where one
//! leads.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Plain,
    Bold,
    Code,
}

#[derive(Debug, PartialEq)]
pub enum Row {
    Text(Vec<(Style, String)>),
    /// Commands or output, which may have many lines.
    Block(String),
}

pub fn rows(text: &str) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut block: Option<Vec<&str>> = None;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            match block.take() {
                Some(lines) => rows.push(Row::Block(lines.join("\n"))),
                None => block = Some(Vec::new()),
            }
        } else if let Some(lines) = &mut block {
            lines.push(line);
        } else {
            rows.push(Row::Text(spans(line)));
        }
    }
    // Never closed, because the answer was cut off.
    if let Some(lines) = block {
        rows.push(Row::Block(lines.join("\n")));
    }
    rows
}

fn spans(line: &str) -> Vec<(Style, String)> {
    let text = line.trim_start();
    let title = text.trim_start_matches('#');
    if (1..=6).contains(&(text.len() - title.len())) && title.starts_with(' ') {
        return vec![(Style::Bold, title.trim().replace("**", "").replace('`', ""))];
    }
    let indent = &line[..line.len() - text.len()];
    match text.strip_prefix("- ").or_else(|| text.strip_prefix("* ")) {
        Some(item) => inline(&format!("{indent}• {item}")),
        None => inline(line),
    }
}

fn inline(mut rest: &str) -> Vec<(Style, String)> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    while let Some(first) = rest.chars().next() {
        let found = marked(rest, "`")
            .map(|(inside, after)| (Style::Code, inside.to_owned(), after))
            .or_else(|| {
                let (inside, after) = marked(rest, "**")?;
                let words = inside.trim() == inside;
                words.then(|| (Style::Bold, inside.replace('`', ""), after))
            });
        if let Some((style, inside, after)) = found {
            if !plain.is_empty() {
                spans.push((Style::Plain, std::mem::take(&mut plain)));
            }
            spans.push((style, inside));
            rest = after;
        } else {
            plain.push(first);
            rest = &rest[first.len_utf8()..];
        }
    }
    if !plain.is_empty() {
        spans.push((Style::Plain, plain));
    }
    spans
}

/// What is between two marks at the start of a text, and what comes after.
fn marked<'a>(text: &'a str, mark: &str) -> Option<(&'a str, &'a str)> {
    let (inside, after) = text.strip_prefix(mark)?.split_once(mark)?;
    (!inside.is_empty()).then_some((inside, after))
}

/// The text as Telegram takes it. Everything but the marks is escaped.
pub fn html(text: &str) -> String {
    let rows: Vec<String> = rows(text)
        .into_iter()
        .map(|row| match row {
            Row::Block(text) => format!("<pre>{}</pre>", escape(&text)),
            Row::Text(spans) => spans
                .into_iter()
                .map(|(style, text)| match style {
                    Style::Plain => escape(&text),
                    Style::Bold => format!("<b>{}</b>", escape(&text)),
                    Style::Code => format!("<code>{}</code>", escape(&text)),
                })
                .collect(),
        })
        .collect();
    rows.join("\n")
}

pub fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::html;

    #[test]
    fn simple_markdown_is_shown_and_the_rest_is_left_alone() {
        for (text, expected) in [
            ("## Disk `full`", "<b>Disk full</b>"),
            (
                "**91%** of `/var/log`",
                "<b>91%</b> of <code>/var/log</code>",
            ),
            ("- one\n  - two", "• one\n  • two"),
            (
                "```sh\ndu -h <x>\n\n```\nok",
                "<pre>du -h &lt;x&gt;\n</pre>\nok",
            ),
            ("```\ncut off", "<pre>cut off</pre>"),
            ("`a **b** <c>`", "<code>a **b** &lt;c&gt;</code>"),
            (
                "2 ** 3 ** 4, a_b_c, #1 & `",
                "2 ** 3 ** 4, a_b_c, #1 &amp; `",
            ),
            ("[bank](http://x.test)", "[bank](http://x.test)"),
            ("**🎉é**", "<b>🎉é</b>"),
        ] {
            assert_eq!(html(text), expected);
        }
    }
}
