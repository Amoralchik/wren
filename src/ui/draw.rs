//! Draws the window. Reads the app's state and changes nothing but the
//! scroll position, which it keeps inside the chat.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::input::Input;
use super::service::State;
use super::{App, Screen};
use crate::agent::tools::{SAFE_COMMANDS, SAFE_FOLDERS};
use crate::jobs::queue::{ASKING, DONE, FAILED, Job, Kind as JobKind, RUNNING};
use crate::jobs::steps::Step;
use crate::markup::{self, Row};
use crate::memory::File;
use crate::settings::{FIELDS, Kind};
use crate::skills;

const ACCENT: Color = Color::Cyan;
const DIM: Style = Style::new().fg(Color::DarkGray);
const SIDEBAR_WIDTH: u16 = 28;
/// Below this the list of chats makes room for the chat itself.
const MIN_WIDTH_FOR_SIDEBAR: u16 = 76;
const MAX_INPUT_ROWS: usize = 6;
const LABEL_WIDTH: usize = 25;
/// The steps of a running job that fit without pushing the chat away.
const SHOWN_STEPS: usize = 8;
/// One half of a blink.
const BLINK_MILLIS: u128 = 500;
/// How many blinks a phrase stays.
const PHRASE_BEATS: usize = 12;
/// What she says while she thinks. They claim nothing about the work.
const PHRASES: [&str; 8] = [
    "Tilting her head",
    "Hopping closer",
    "Following a trail",
    "Listening closely",
    "Turning over leaves",
    "Gathering twigs",
    "Pecking away at it",
    "Flitting from branch to branch",
];

pub fn draw(frame: &mut Frame, app: &mut App) {
    let [header, notice, body, keys] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    draw_header(frame, app, header);
    if let Some(text) = &app.notice {
        let line = match text {
            Ok(text) => Line::from(format!(" {text}")).fg(Color::Green),
            Err(text) => Line::from(format!(" {text}")).fg(Color::Red),
        };
        frame.render_widget(line, notice);
    }
    let help = match app.screen {
        Screen::Chat => {
            draw_chat_screen(frame, app, body);
            " Enter send  Up/Down switch chat  Ctrl+N new chat  PgUp/PgDn scroll  Tab watches  Ctrl+C quit"
        }
        Screen::Watches => {
            draw_watches(frame, app, body);
            " Enter add  Up/Down choose  Ctrl+D remove  Tab memory  Ctrl+C quit"
        }
        Screen::Memory => {
            draw_memory(frame, app, body);
            " Up/Down choose  A approve  O allow once  X reject  PgUp/PgDn scroll  Tab settings  Ctrl+C quit"
        }
        Screen::Settings => {
            draw_settings(frame, app, body);
            " Up/Down choose  Ctrl+S save  Ctrl+U clear  Esc undo  Tab save and chat  Ctrl+C quit"
        }
    };
    frame.render_widget(Line::styled(help, DIM), keys);
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let memory = match app.suggestions.len() {
        0 => " Memory ".to_owned(),
        waiting => format!(" Memory ({waiting}) "),
    };
    let tab = |name: &str, screen: Screen| {
        let style = if app.screen == screen {
            Style::new().fg(Color::Black).bg(ACCENT)
        } else {
            DIM
        };
        Span::styled(name.to_owned(), style)
    };
    let mut line = vec![
        " Wren  ".bold(),
        tab(" Chat ", Screen::Chat),
        " ".into(),
        tab(" Watches ", Screen::Watches),
        " ".into(),
        tab(&memory, Screen::Memory),
        " ".into(),
        tab(" Settings ", Screen::Settings),
        "  ".into(),
    ];
    let working = match app.running {
        0 => String::new(),
        1 => ", working on 1 thing".to_owned(),
        count => format!(", working on {count} things"),
    };
    match &app.daemon {
        State::Own => {
            line.push(format!("● awake while this window is open{working}").fg(Color::Green));
        }
        State::External => line.push(format!("● awake{working}").fg(Color::Green)),
        State::Stopped(problem) => {
            line.push("○ stopped".fg(Color::Red));
            if let Some(problem) = problem {
                line.push(format!(": {problem}").fg(Color::Red));
            }
            line.push(Span::styled(
                if app.unsaved() {
                    "  Ctrl+R saves the settings and starts her"
                } else {
                    "  Ctrl+R starts her"
                },
                DIM,
            ));
        }
    }
    frame.render_widget(Line::from(line), area);
}

fn draw_chat_screen(frame: &mut Frame, app: &mut App, area: Rect) {
    let mut chat_area = area;
    if area.width >= MIN_WIDTH_FOR_SIDEBAR {
        let [sidebar, rest] =
            Layout::horizontal([Constraint::Length(SIDEBAR_WIDTH), Constraint::Min(1)]).areas(area);
        draw_sidebar(frame, app, sidebar);
        chat_area = rest;
    }

    let title = if app.chat.is_some() {
        " Message "
    } else {
        " New chat: ask her anything about the server "
    };
    let messages = draw_input(frame, &app.message, title, chat_area);
    draw_messages(frame, app, messages);
}

/// Draws a text box at the bottom, as tall as its text needs, and returns the
/// area above it.
fn draw_input(frame: &mut Frame, text: &Input, title: &'static str, area: Rect) -> Rect {
    let text_width = usize::from(area.width.saturating_sub(4));
    let (rows, cursor_row, cursor_column) = text.rows(text_width);
    let shown = rows.len().min(MAX_INPUT_ROWS);
    // Keeps the cursor's row in view when the message is taller than the box.
    let first = (cursor_row + 1).saturating_sub(shown);
    let [above, input] =
        Layout::vertical([Constraint::Min(1), Constraint::Length(cells(shown) + 2)]).areas(area);

    let block = Block::bordered().border_style(ACCENT).title(title);
    let inside = block.inner(input);
    let lines: Vec<Line> = rows
        .into_iter()
        .skip(first)
        .take(shown)
        .map(Line::from)
        .collect();
    frame.render_widget(Paragraph::new(lines).block(block), input);
    frame.set_cursor_position(Position::new(
        inside.x + cells(cursor_column),
        inside.y + cells(cursor_row - first),
    ));
    above
}

fn draw_watches(frame: &mut Frame, app: &App, area: Rect) {
    let title = " New watch, such as: every 30m is the disk over 80% full? ";
    let area = draw_input(frame, &app.new_watch, title, area);
    let width = usize::from(area.width.saturating_sub(2));

    let mut lines = Vec::new();
    // Where the chosen watch ends, to keep it in view.
    let mut end = 0;
    for (index, watch) in app.watches.iter().enumerate() {
        let chosen = index == app.selected_watch;
        for (row, text) in wrap(&watch.describe(), width).into_iter().enumerate() {
            let line = Line::from(format!(" {text}"));
            lines.push(if row > 0 {
                line
            } else if chosen {
                line.fg(ACCENT).bold()
            } else {
                line.bold()
            });
        }
        if chosen {
            end = lines.len();
        }
        lines.push(Line::default());
    }
    if lines.is_empty() {
        let help = "Nothing is being watched. A watch checks something on a schedule and stays \
            silent until it changes. Begin with when to check: every 30m, every 2h, daily 08:00, \
            or cron such as 0 9 * * 1.";
        lines.extend(
            wrap(help, width)
                .into_iter()
                .map(|row| Line::styled(format!(" {row}"), DIM)),
        );
    } else if app.daemon != State::External {
        lines.push(Line::styled(
            " These only run while this window is open.",
            Style::new().fg(Color::Yellow),
        ));
    }
    let first = end.saturating_sub(usize::from(area.height));
    let lines: Vec<Line> = lines.into_iter().skip(first).collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_sidebar(frame: &mut Frame, app: &App, area: Rect) {
    let width = usize::from(area.width.saturating_sub(4));
    let row = |mark: &str, title: &str, open: bool| {
        let text = format!(" {mark} {}", shorten(title, width.saturating_sub(1)));
        if open {
            Line::from(text).fg(ACCENT).bold()
        } else {
            Line::from(text)
        }
    };
    let mut lines = vec![row("+", "New chat", app.chat.is_none())];
    lines.extend(app.chats.iter().map(|chat| {
        let mark = match (chat.busy, beat(app) % 2) {
            (false, _) => " ",
            (true, 0) => "●",
            (true, _) => "○",
        };
        row(mark, &chat.title, app.chat == Some(chat.id))
    }));

    let block = Block::new()
        .borders(Borders::RIGHT)
        .border_style(DIM)
        .title(" Chats".bold());
    let height = usize::from(block.inner(area).height);
    let open = app
        .chat
        .and_then(|id| app.chats.iter().position(|chat| chat.id == id))
        .map_or(0, |place| place + 1);
    let first = (open + 1).saturating_sub(height);
    let lines: Vec<Line> = lines.into_iter().skip(first).collect();
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_messages(frame: &mut Frame, app: &mut App, area: Rect) {
    let width = usize::from(area.width.saturating_sub(2));
    let mut lines = Vec::new();
    for job in &app.jobs {
        add_job(&mut lines, job, &app.daemon, width);
        if job.status == RUNNING {
            let steps = app.steps.get(&job.id).map_or(&[][..], Vec::as_slice);
            add_work(&mut lines, job, steps, beat(app), width);
        }
    }
    if lines.is_empty() {
        lines.push(Line::styled(
            "Each chat remembers what was said in it, and nothing from other chats.",
            DIM,
        ));
        lines.push(Line::styled(
            "Start a message with /investigate for a long task that ends in a report.",
            DIM,
        ));
        lines.push(Line::styled(
            "Send /review to have her look for things to improve on the server.",
            DIM,
        ));
    }

    let hidden = lines.len().saturating_sub(usize::from(area.height));
    app.scroll = app.scroll.min(hidden);
    let first = hidden - app.scroll;
    let lines: Vec<Line> = lines
        .into_iter()
        .skip(first)
        .take(usize::from(area.height))
        .collect();
    let inside = Rect {
        x: area.x + 1,
        width: area.width.saturating_sub(2),
        ..area
    };
    frame.render_widget(Paragraph::new(lines), inside);
}

/// Counts up twice a second, for all that moves.
fn beat(app: &App) -> usize {
    usize::try_from(app.opened.elapsed().as_millis() / BLINK_MILLIS).unwrap_or(0)
}

/// What a running job did so far, and a sign of life.
fn add_work(lines: &mut Vec<Line<'static>>, job: &Job, steps: &[Step], beat: usize, width: usize) {
    let on = beat.is_multiple_of(2);
    let hidden = steps.len().saturating_sub(SHOWN_STEPS);
    if hidden > 0 {
        lines.push(Line::styled(format!("  {hidden} earlier steps"), DIM));
    }
    for step in &steps[hidden..] {
        let mark = if step.found.is_some() || on {
            "● "
        } else {
            "○ "
        };
        lines.push(Line::from(vec![
            Span::styled(mark, ACCENT),
            shorten(&step.doing, width.saturating_sub(2)).into(),
        ]));
        let found = step.found.as_deref().unwrap_or_default();
        let detail = match (step.what.as_str(), found) {
            ("", _) => continue,
            (what, "") => what.to_owned(),
            (what, found) => format!("{what}  → {found}"),
        };
        let detail = shorten(&detail, width.saturating_sub(4));
        lines.push(Line::styled(format!("  └ {detail}"), DIM));
    }
    if !steps.is_empty() {
        lines.push(Line::default());
    }
    let turn = beat / PHRASE_BEATS + usize::try_from(job.id).unwrap_or(0);
    lines.push(Line::from(vec![
        Span::styled(PHRASES[turn % PHRASES.len()], Color::Magenta),
        // The tail of the wren in the logo.
        Span::styled(if on { "▌ " } else { "  " }, ACCENT),
        Span::styled(job.used(), DIM),
    ]));
    lines.push(Line::default());
}

/// The rows of an answer. One that is all bold, such as a title, stays so.
fn answer_rows(answer: &str) -> Vec<(String, Style)> {
    let row = |row| match row {
        Row::Block(text) => {
            let text = format!("  {}", text.replace('\n', "\n  "));
            (text, Style::new().fg(Color::Yellow))
        }
        Row::Text(spans) => {
            let bold = spans.iter().all(|(style, _)| *style == markup::Style::Bold);
            let style = if bold {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            };
            (spans.into_iter().map(|(_, text)| text).collect(), style)
        }
    };
    markup::rows(answer).into_iter().map(row).collect()
}

/// A question, and what came of it unless it is still being worked on.
fn add_job(lines: &mut Vec<Line<'static>>, job: &Job, daemon: &State, width: usize) {
    let mut add = |text: &str, style: Style| {
        lines.extend(
            wrap(text, width)
                .into_iter()
                .map(|row| Line::styled(row, style)),
        );
    };
    let you = match job.kind {
        JobKind::Ask | JobKind::Watch => "You",
        JobKind::Investigate => "You, to investigate",
        JobKind::Review => "You, for a review",
        JobKind::Trigger => "A trigger",
    };
    add(you, Style::new().fg(ACCENT).add_modifier(Modifier::BOLD));
    add(&job.request, Style::new());
    add("", DIM);
    add(
        "Wren",
        Style::new().fg(Color::Magenta).add_modifier(Modifier::BOLD),
    );
    let note = job.note.as_deref().unwrap_or_default();
    match job.status.as_str() {
        DONE => {
            let answer = job.answer.as_deref().unwrap_or_default().trim();
            for (text, style) in answer_rows(answer) {
                for row in wrap_item(&text, width) {
                    add(&row, style);
                }
            }
            if !note.is_empty() {
                add(
                    &format!("Stopped early: {note}"),
                    Style::new().fg(Color::Yellow),
                );
            }
            add("", DIM);
            add(&job.used(), DIM);
        }
        FAILED => {
            add(&format!("Failed: {note}"), Style::new().fg(Color::Red));
            if let Some(hint) = job.retry_hint() {
                add(&hint, DIM);
            }
        }
        RUNNING => return,
        ASKING => add(
            "She needs your permission to go on: press Tab until you see her suggestion.",
            Style::new().fg(Color::Yellow),
        ),
        _ if matches!(daemon, State::Stopped(_)) => {
            add(
                "waiting: she is stopped, press Ctrl+R to start her",
                Style::new().fg(Color::Yellow),
            );
        }
        _ => add("waiting for her turn...", DIM),
    }
    add("", DIM);
}

fn draw_memory(frame: &mut Frame, app: &mut App, area: Rect) {
    let width = usize::from(area.width.saturating_sub(4));
    let mut lines = Vec::new();
    let mut add = |text: &str, style: Style| {
        lines.extend(
            wrap(text, width)
                .into_iter()
                .map(|row| Line::styled(format!("  {row}"), style)),
        );
    };
    let title = Style::new().add_modifier(Modifier::BOLD);
    if !app.suggestions.is_empty() {
        add("She suggests:", title);
    }
    for (index, suggestion) in app.suggestions.iter().enumerate() {
        let chosen = index == app.selected_suggestion;
        let mark = if chosen { ">" } else { " " };
        let style = if chosen { title.fg(ACCENT) } else { title };
        add(&format!("{mark} {}", suggestion.question()), style);
        let is_diff = suggestion.is_diff();
        for change in suggestion.details().lines() {
            let style = match change.get(..2) {
                Some("+ ") if is_diff => Style::new().fg(Color::Green),
                Some("- ") if is_diff => Style::new().fg(Color::Red),
                _ => Style::new(),
            };
            add(&format!("    {change}"), style);
        }
        add("", DIM);
    }
    for file in File::ALL {
        add(&format!("What she knows about {}", file.about()), title);
        let facts = file.load(&app.data_dir);
        match facts.trim() {
            "" => add("Nothing yet. She suggests facts after a job.", DIM),
            facts => add(facts, Style::new()),
        }
        add(&file.path(&app.data_dir).display().to_string(), DIM);
        add("", DIM);
    }

    add("Skills", title);
    let style = match skills::list(&app.data_dir).len() {
        0 => DIM,
        _ => Style::new(),
    };
    add(&skills::overview(&app.data_dir), style);

    let hidden = lines.len().saturating_sub(usize::from(area.height));
    app.memory_scroll = app.memory_scroll.min(hidden);
    let lines: Vec<Line> = lines.into_iter().skip(app.memory_scroll).collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_settings(frame: &mut Frame, app: &App, area: Rect) {
    let mut lines = Vec::new();
    // In a small window the lines below matter more than the gaps.
    let roomy = area.height >= 28;
    // Two columns for the marker and one for the cursor.
    let width = usize::from(area.width).saturating_sub(LABEL_WIDTH + 3);
    let mut cursor = None;
    for (index, (field, entry)) in FIELDS.iter().zip(&app.entries).enumerate() {
        let selected = index == app.selected;
        let text = entry.input.text();
        let label = format!(
            "{} {:<LABEL_WIDTH$}",
            if selected { ">" } else { " " },
            field.label
        );
        let label = if selected {
            label.fg(ACCENT).bold()
        } else {
            label.into()
        };
        let (rows, row, column) = entry.input.rows(width);
        let value = if text.is_empty() {
            Span::styled(field.placeholder, DIM)
        } else if field.kind == Kind::Secret {
            Span::from(shorten(&mask(&text), width))
        } else if selected {
            Span::from(rows[row].clone())
        } else {
            Span::from(shorten(&text, width))
        };
        if selected {
            let column = match field.kind {
                Kind::Secret => mask(&text).width().min(width),
                _ => column,
            };
            cursor = Some((lines.len(), column));
        }
        lines.push(Line::from(vec![label, value]));
        if roomy && matches!(index, 2 | 4 | 7 | 10) {
            lines.push(Line::default());
        }
    }

    let field = &FIELDS[app.selected];
    let entry = &app.entries[app.selected];
    lines.push(Line::default());
    let mut help = field.help.to_owned();
    if entry.fixed {
        help = format!(
            "Set by the environment variable {}. Change it there.",
            field.name
        );
    } else if field.kind == Kind::Secret && app.replace && !entry.input.text().is_empty() {
        help.push_str(" Typing or pasting replaces the whole value.");
    }
    let indent = usize::from(area.width).saturating_sub(4);
    lines.extend(
        wrap(&help, indent)
            .into_iter()
            .map(|row| Line::from(format!("  {row}"))),
    );

    lines.push(Line::default());
    if app.unsaved() {
        lines.push(
            Line::from("  Not saved yet: press Ctrl+S, or Tab to save and chat.").fg(Color::Yellow),
        );
    }
    let mut facts = vec![
        app.spending.clone(),
        format!(
            "Settings file: {}",
            crate::settings::file_path(&app.data_dir).display()
        ),
    ];
    for (name, cannot) in [
        (SAFE_COMMANDS, "run no commands"),
        (SAFE_FOLDERS, "read no files"),
    ] {
        let list = app.data_dir.join(name);
        if !list.exists() {
            facts.push(format!(
                "She can {cannot} yet: there is no {}. Copy docs/{} there to allow some.",
                list.display(),
                name.replace(".txt", ".example.txt")
            ));
        }
    }
    for fact in facts {
        lines.extend(
            wrap(&fact, indent)
                .into_iter()
                .map(|row| Line::styled(format!("  {row}"), DIM)),
        );
    }

    frame.render_widget(Paragraph::new(lines), area);
    if let Some((row, column)) = cursor {
        let position = Position::new(
            area.x + cells(LABEL_WIDTH + 2 + column),
            area.y + cells(row),
        );
        if area.contains(position) {
            frame.set_cursor_position(position);
        }
    }
}

/// Dots, with the last four characters of a long secret to recognise it by.
fn mask(secret: &str) -> String {
    let length = secret.chars().count();
    let shown = if length >= 12 { 4 } else { 0 };
    let end: String = secret.chars().skip(length - shown).collect();
    format!("{}{end}", "•".repeat((length - shown).min(16)))
}

/// The text on one line, cut to `width` columns.
fn shorten(text: &str, width: usize) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.width() <= width {
        return text;
    }
    let mut kept = String::new();
    for c in text.chars() {
        if kept.width() + c.width().unwrap_or(0) + 1 > width {
            break;
        }
        kept.push(c);
    }
    format!("{kept}…")
}

/// Breaks text into rows of at most `width` columns, between words where it
/// can. Keeps line breaks and indentation, so lists and code stay readable.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    for line in text.replace('\t', "    ").split('\n') {
        let mut row = String::new();
        let mut row_width = 0;
        for word in line.split_inclusive(' ') {
            // A space at the end of a row may hang over the edge.
            if row_width > 0 && row_width + word.trim_end().width() > width {
                rows.push(std::mem::take(&mut row).trim_end().to_owned());
                row_width = 0;
            }
            for c in word.chars().filter(|c| !c.is_control()) {
                let c_width = c.width().unwrap_or(0);
                if row_width + c_width > width {
                    if c == ' ' {
                        continue;
                    }
                    rows.push(std::mem::take(&mut row));
                    row_width = 0;
                }
                row.push(c);
                row_width += c_width;
            }
        }
        rows.push(row.trim_end().to_owned());
    }
    rows
}

/// The same, but the rest of a list item goes under its text.
fn wrap_item(text: &str, width: usize) -> Vec<String> {
    let mark = match text.split_once("• ") {
        Some((indent, _)) if indent.trim().is_empty() => format!("{indent}• "),
        _ => return wrap(text, width),
    };
    let rows = wrap(
        &text[mark.len()..],
        width.saturating_sub(mark.width()).max(1),
    );
    let under = " ".repeat(mark.width());
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| format!("{}{row}", if index == 0 { &mark } else { &under }))
        .collect()
}

/// Screen positions fit in 16 bits; anything larger is off screen anyway.
fn cells(count: usize) -> u16 {
    u16::try_from(count).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::{mask, shorten, wrap, wrap_item};

    #[test]
    fn wraps_between_words_and_keeps_the_layout() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("a\n\n  - b", 10), ["a", "", "  - b"]);
        assert_eq!(wrap("abcdefgh", 3), ["abc", "def", "gh"]);
        assert_eq!(wrap("日本語", 4), ["日本", "語"]);
        assert_eq!(wrap("", 5), [""]);
        assert_eq!(wrap("red \u{1b}[31m", 20), ["red [31m"]);
    }

    #[test]
    fn a_list_item_stays_under_its_mark() {
        assert_eq!(wrap_item("• one two", 6), ["• one", "  two"]);
        assert_eq!(wrap_item("  • one two", 8), ["  • one", "    two"]);
        assert_eq!(wrap_item("one • two", 5), ["one •", "two"]);
    }

    #[test]
    fn shortens_to_the_width() {
        assert_eq!(shorten("a  b\nc", 10), "a b c");
        assert_eq!(shorten("abcdef", 4), "abc…");
    }

    #[test]
    fn a_masked_secret_shows_at_most_its_end() {
        assert_eq!(mask("short"), "•••••");
        assert_eq!(mask("sk-or-v1-abcd1234"), "•••••••••••••1234");
    }
}
