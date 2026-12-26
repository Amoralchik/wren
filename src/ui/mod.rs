//! `wren ui`: a terminal window to set Wren up and chat with her.
//!
//! It works on the same data folder as the daemon. Questions go through the
//! job queue like any other, so nothing is lost when the window closes.

mod draw;
mod input;
mod service;

use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers,
};
use ratatui::crossterm::execute;

use crate::access::Lasts;
use crate::jobs::queue::{Chat, Job, Kind as JobKind, Queue, RUNNING, after_command};
use crate::jobs::steps::{self, Step};
use crate::settings::{self, FIELDS, Kind};
use crate::spending::{self, Limits};
use crate::suggestions::{self, Suggestion};
use crate::watches::{self, Watch};
use input::Input;
use service::{Service, State};

const REFRESH: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Chat,
    Watches,
    Memory,
    Settings,
}

/// One setting as it is being edited.
struct Entry {
    input: Input,
    /// Set by the environment, so a saved value would have no effect.
    fixed: bool,
}

struct App {
    data_dir: PathBuf,
    queue: Queue,
    service: Service,
    daemon: State,
    screen: Screen,
    quit: bool,

    chats: Vec<Chat>,
    /// The open chat, or `None` for one that has no message yet.
    chat: Option<i64>,
    jobs: Vec<Job>,
    /// What each running job of the chat did so far.
    steps: BTreeMap<i64, Vec<Step>>,
    /// How many jobs she is working on, in any chat or none.
    running: u32,
    opened: Instant,
    message: Input,
    /// Lines scrolled up from the newest one.
    scroll: usize,

    watches: Vec<Watch>,
    new_watch: Input,
    selected_watch: usize,
    /// The watch that goes away when Ctrl+D is pressed again.
    removing: Option<i64>,

    suggestions: Vec<Suggestion>,
    selected_suggestion: usize,
    /// Lines scrolled down in what she remembers.
    memory_scroll: usize,

    /// Today and this month against the limits.
    spending: String,
    entries: Vec<Entry>,
    selected: usize,
    /// The next key replaces the whole value: nobody edits half a key.
    replace: bool,
    notice: Option<Result<String, String>>,
}

/// Opens the window and returns when the owner closes it.
pub fn run(data_dir: &Path) -> Result<(), String> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err("the UI needs a terminal".to_owned());
    }
    let mut app = App::open(data_dir)?;
    if app.ready() {
        app.start_daemon();
    }

    let mut terminal =
        ratatui::try_init().map_err(|error| format!("could not open the UI: {error}"))?;
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let result = main_loop(&mut terminal, &mut app);
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    let _ = std::io::stdout().flush();
    result
}

fn main_loop(terminal: &mut DefaultTerminal, app: &mut App) -> Result<(), String> {
    let failed = |error: std::io::Error| format!("terminal error: {error}");
    let mut refreshed = Instant::now();
    while !app.quit {
        terminal
            .draw(|frame| draw::draw(frame, app))
            .map_err(failed)?;

        // Take everything that is waiting, then draw once.
        let mut events = Vec::new();
        let mut wait = REFRESH.saturating_sub(refreshed.elapsed());
        while event::poll(wait).map_err(failed)? {
            events.push(event::read().map_err(failed)?);
            wait = Duration::ZERO;
        }
        app.handle(events);
        if refreshed.elapsed() >= REFRESH {
            app.refresh();
            refreshed = Instant::now();
        }
    }
    Ok(())
}

impl App {
    fn open(data_dir: &Path) -> Result<Self, String> {
        let queue = Queue::open(&crate::database_path(data_dir))?;
        let mut app = Self {
            data_dir: data_dir.to_owned(),
            queue,
            service: Service::new(data_dir),
            daemon: State::Stopped(None),
            screen: Screen::Chat,
            quit: false,
            chats: Vec::new(),
            chat: None,
            jobs: Vec::new(),
            steps: BTreeMap::new(),
            running: 0,
            opened: Instant::now(),
            message: Input::default(),
            scroll: 0,
            watches: Vec::new(),
            new_watch: Input::default(),
            selected_watch: 0,
            removing: None,
            suggestions: Vec::new(),
            selected_suggestion: 0,
            memory_scroll: 0,
            spending: String::new(),
            entries: Vec::new(),
            selected: 0,
            replace: true,
            notice: None,
        };
        app.load_entries();
        app.refresh();
        app.chat = app.chats.first().map(|chat| chat.id);
        app.refresh();
        if settings::check(&app.effective()).is_err() {
            app.screen = Screen::Settings;
            app.offer_dot_env(Path::new(".env"));
        }
        Ok(app)
    }

    /// Fills the form with what is saved, or fixed by the environment.
    fn load_entries(&mut self) {
        let mut saved = settings::load(&settings::file_path(&self.data_dir));
        self.entries = FIELDS
            .iter()
            .map(|field| {
                let fixed = settings::from_environment(field.name);
                Entry {
                    fixed: fixed.is_some(),
                    input: Input::new(
                        &fixed
                            .or_else(|| saved.remove(field.name))
                            .unwrap_or_default(),
                    ),
                }
            })
            .collect();
    }

    /// On the first run, takes over the values of a `.env` in this folder.
    /// They are only used once the owner saves them.
    fn offer_dot_env(&mut self, path: &Path) {
        if settings::file_path(&self.data_dir).exists() {
            return;
        }
        let mut found = settings::load(path);
        let mut filled = false;
        for (field, entry) in FIELDS.iter().zip(&mut self.entries) {
            if let Some(value) = found.remove(field.name).filter(|_| !entry.fixed) {
                entry.input = Input::new(&value);
                filled = true;
            }
        }
        if filled {
            self.notice = Some(Ok(
                "Filled in from .env in this folder. Press Ctrl+S to save and start.".to_owned(),
            ));
        }
    }

    /// The form's values, the way the daemon would see them.
    fn effective(&self) -> BTreeMap<String, String> {
        FIELDS
            .iter()
            .zip(&self.entries)
            .map(|(field, entry)| (field.name.to_owned(), entry.input.text().trim().to_owned()))
            .filter(|(_, value)| !value.is_empty())
            .collect()
    }

    fn refresh(&mut self) {
        self.daemon = self.service.state();
        if let Err(error) = self.reload() {
            self.notice = Some(Err(error));
        }
    }

    fn reload(&mut self) -> Result<(), String> {
        self.chats = self.queue.chats()?;
        self.watches = watches::list(&self.queue)?;
        self.suggestions = suggestions::waiting(&self.queue)?;
        self.spending = Limits::from_settings()
            .and_then(|limits| spending::summary(&self.queue, limits))
            .unwrap_or_else(|error| error);
        self.selected_suggestion = self
            .selected_suggestion
            .min(self.suggestions.len().saturating_sub(1));
        self.selected_watch = self
            .selected_watch
            .min(self.watches.len().saturating_sub(1));
        self.jobs = match self.chat {
            Some(chat) => self.queue.chat_jobs(chat)?,
            None => Vec::new(),
        };
        self.running = self.queue.running()?;
        self.steps = self
            .jobs
            .iter()
            .filter(|job| job.status == RUNNING)
            .map(|job| (job.id, steps::read(&self.data_dir, job.id)))
            .collect();
        Ok(())
    }

    fn start_daemon(&mut self) {
        if let Err(error) = self.service.start() {
            self.notice = Some(Err(error));
        }
        self.daemon = self.service.state();
    }

    /// Handles input that arrived together.
    fn handle(&mut self, events: Vec<Event>) {
        // Windows also reports keys being let go, which means nothing here.
        let mut events = events
            .into_iter()
            .filter(|event| !matches!(event, Event::Key(key) if key.kind == KeyEventKind::Release))
            .peekable();
        while let Some(event) = events.next() {
            match event {
                // Some terminals paste as plain key presses. An Enter with
                // another key right behind it is a pasted line break.
                Event::Key(key) => self.key(key, matches!(events.peek(), Some(Event::Key(_)))),
                Event::Paste(text) => self.paste(&text),
                _ => {}
            }
        }
    }

    fn key(&mut self, key: KeyEvent, pasted: bool) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('c' | 'q') if ctrl => self.quit = true,
            // Starting her without what is on the screen would only confuse.
            KeyCode::Char('r') if ctrl && self.unsaved() => self.save(),
            KeyCode::Char('r') if ctrl => self.start_daemon(),
            KeyCode::Tab => self.switch_screen(),
            _ => match self.screen {
                Screen::Chat => self.chat_key(key, ctrl, pasted),
                Screen::Watches => self.watches_key(key, ctrl, pasted),
                Screen::Memory => self.memory_key(key, ctrl),
                Screen::Settings => self.settings_key(key, ctrl),
            },
        }
    }

    fn switch_screen(&mut self) {
        self.notice = None;
        if self.screen == Screen::Settings && self.unsaved() {
            // Otherwise she would quietly go on with the old settings.
            self.save();
            if let Some(Err(error)) = &mut self.notice {
                error.push_str(". Esc undoes your changes.");
                return;
            }
        }
        self.screen = match self.screen {
            Screen::Chat => Screen::Watches,
            Screen::Watches => Screen::Memory,
            Screen::Memory => Screen::Settings,
            Screen::Settings => Screen::Chat,
        };
    }

    fn paste(&mut self, text: &str) {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        match self.screen {
            Screen::Chat => self.message.insert(&text),
            Screen::Watches => self.new_watch.insert(&text),
            Screen::Memory => {}
            Screen::Settings => self.edit_entry(|input| input.insert(&text.replace('\n', ""))),
        }
    }

    fn chat_key(&mut self, key: KeyEvent, ctrl: bool, pasted: bool) {
        match key.code {
            KeyCode::Enter if pasted || key.modifiers.contains(KeyModifiers::ALT) => {
                self.message.insert("\n");
            }
            KeyCode::Enter => self.send(),
            KeyCode::Char('n') if ctrl => self.show_chat(None),
            KeyCode::Up => self.step_chat(false),
            KeyCode::Down => self.step_chat(true),
            // Drawing caps this at the top of the chat.
            KeyCode::PageUp => self.scroll += 10,
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(10),
            _ => edit(&mut self.message, key, ctrl),
        }
    }

    fn send(&mut self) {
        let text = self.message.text();
        if let Some(watch) = after_command(&text, "/watch") {
            self.add_watch(watch);
            if matches!(self.notice, Some(Ok(_))) {
                self.message.clear();
                self.screen = Screen::Watches;
            }
            return;
        }
        let (kind, request) = JobKind::of_message(&text);
        if request.is_empty() {
            if kind == JobKind::Investigate {
                self.notice = Some(Err("Say what to investigate, on the same line.".to_owned()));
            }
            return;
        }
        match self.queue.enqueue_in_chat(request, self.chat, kind) {
            Ok(chat) => {
                self.notice = None;
                self.message.clear();
                self.show_chat(Some(chat));
            }
            // The text stays in the box, so nothing has to be typed again.
            Err(error) => self.notice = Some(Err(error)),
        }
    }

    fn show_chat(&mut self, chat: Option<i64>) {
        self.chat = chat;
        self.scroll = 0;
        self.refresh();
    }

    /// Moves through the list, where a new chat sits above the newest one.
    fn step_chat(&mut self, down: bool) {
        let place = self
            .chat
            .and_then(|open| self.chats.iter().position(|chat| chat.id == open));
        let next = match (place, down) {
            (None, true) => Some(0),
            (Some(place), true) => Some((place + 1).min(self.chats.len() - 1)),
            (None | Some(0), false) => None,
            (Some(place), false) => Some(place - 1),
        };
        self.show_chat(next.and_then(|place| self.chats.get(place)).map(|c| c.id));
    }

    fn watches_key(&mut self, key: KeyEvent, ctrl: bool, pasted: bool) {
        let removing = self.removing.take();
        match key.code {
            KeyCode::Enter if pasted => self.new_watch.insert("\n"),
            KeyCode::Enter if self.new_watch.text().trim().is_empty() => {}
            KeyCode::Enter => {
                self.add_watch(&self.new_watch.text());
                if matches!(self.notice, Some(Ok(_))) {
                    self.new_watch.clear();
                    self.selected_watch = self.watches.len().saturating_sub(1);
                }
            }
            KeyCode::Up => self.selected_watch = self.selected_watch.saturating_sub(1),
            KeyCode::Down => {
                let last = self.watches.len().saturating_sub(1);
                self.selected_watch = (self.selected_watch + 1).min(last);
            }
            KeyCode::Char('d') if ctrl => self.remove_watch(removing),
            _ => edit(&mut self.new_watch, key, ctrl),
        }
    }

    fn memory_key(&mut self, key: KeyEvent, ctrl: bool) {
        match key.code {
            KeyCode::Up => self.selected_suggestion = self.selected_suggestion.saturating_sub(1),
            KeyCode::Down => {
                let last = self.suggestions.len().saturating_sub(1);
                self.selected_suggestion = (self.selected_suggestion + 1).min(last);
            }
            // Drawing caps this at the end.
            KeyCode::PageDown => self.memory_scroll += 10,
            KeyCode::PageUp => self.memory_scroll = self.memory_scroll.saturating_sub(10),
            KeyCode::Char('a') if !ctrl => self.judge(Some(Lasts::Always)),
            KeyCode::Char('o') if !ctrl => self.judge(Some(Lasts::Once)),
            KeyCode::Char('x') if !ctrl => self.judge(None),
            _ => {}
        }
    }

    fn judge(&mut self, word: Option<Lasts>) {
        let Some(suggestion) = self.suggestions.get(self.selected_suggestion) else {
            return;
        };
        // Everything else is for good.
        if word == Some(Lasts::Once) && !suggestion.is_access() {
            return;
        }
        self.notice = Some(suggestions::judge_for(
            &self.queue,
            &self.data_dir,
            suggestion.id,
            word,
        ));
        if let Err(error) = self.reload() {
            self.notice = Some(Err(error));
        }
    }

    fn add_watch(&mut self, text: &str) {
        self.notice = Some(watches::add(&self.queue, text));
        if let Err(error) = self.reload() {
            self.notice = Some(Err(error));
        }
    }

    /// Asks once, and removes the watch when the key is pressed again.
    fn remove_watch(&mut self, confirmed: Option<i64>) {
        let Some(id) = self.watches.get(self.selected_watch).map(|watch| watch.id) else {
            return;
        };
        if confirmed != Some(id) {
            self.removing = Some(id);
            self.notice = Some(Ok(format!("Press Ctrl+D again to remove watch {id}.")));
            return;
        }
        let removed = watches::remove(&self.queue, id).and_then(|_| self.reload());
        self.notice = Some(removed.map(|()| format!("Watch {id} removed.")));
    }

    fn settings_key(&mut self, key: KeyEvent, ctrl: bool) {
        match key.code {
            KeyCode::Char('s') if ctrl => self.save(),
            KeyCode::Esc => {
                self.load_entries();
                self.replace = true;
                self.notice = Some(Ok("Changes undone.".to_owned()));
            }
            KeyCode::Enter if self.selected == FIELDS.len() - 1 => self.save(),
            KeyCode::Up => self.select(self.selected.saturating_sub(1)),
            KeyCode::Down | KeyCode::Enter => {
                self.select((self.selected + 1).min(FIELDS.len() - 1));
            }
            KeyCode::Char(_) | KeyCode::Backspace | KeyCode::Delete if !ctrl => {
                self.edit_entry(|input| edit(input, key, ctrl));
            }
            KeyCode::Char('u') => self.edit_entry(Input::clear),
            // Moves the cursor, which a masked value does not show anyway.
            _ => edit(&mut self.entries[self.selected].input, key, ctrl),
        }
    }

    fn select(&mut self, index: usize) {
        self.selected = index;
        self.replace = true;
    }

    fn edit_entry(&mut self, change: impl FnOnce(&mut Input)) {
        let entry = &mut self.entries[self.selected];
        if entry.fixed {
            return;
        }
        if self.replace && FIELDS[self.selected].kind == Kind::Secret {
            entry.input.clear();
        }
        change(&mut entry.input);
        self.replace = false;
        self.notice = None;
    }

    /// The form's values that belong in the settings file. What the
    /// environment sets stays there, and is not copied to disk.
    fn for_file(&self) -> BTreeMap<String, String> {
        let mut values = self.effective();
        for (field, entry) in FIELDS.iter().zip(&self.entries) {
            if entry.fixed {
                values.remove(field.name);
            }
        }
        values
    }

    /// Whether a daemon started now would find all it needs. What is only on
    /// the screen, such as values offered from `.env`, does not count.
    fn ready(&self) -> bool {
        settings::check(&self.effective()).is_ok() && !self.unsaved()
    }

    fn unsaved(&self) -> bool {
        let mut saved = settings::load(&settings::file_path(&self.data_dir));
        saved.retain(|name, _| {
            FIELDS
                .iter()
                .zip(&self.entries)
                .any(|(field, entry)| field.name == name && !entry.fixed)
        });
        self.for_file() != saved
    }

    fn save(&mut self) {
        let saved = settings::check(&self.effective())
            .and_then(|()| settings::save(&settings::file_path(&self.data_dir), &self.for_file()));
        if let Err(error) = saved {
            // Ctrl+R saves too, and the form is where it can be put right.
            self.screen = Screen::Settings;
            self.notice = Some(Err(error));
            return;
        }
        self.replace = true;
        if self.service.state() == State::External {
            self.notice = Some(Ok(
                "Saved. Restart the daemon to use it: sudo systemctl restart wren".to_owned(),
            ));
        } else {
            self.notice = Some(Ok("Saved. She is using the new settings.".to_owned()));
            self.service.stop();
            self.start_daemon();
        }
    }
}

/// The editing keys every text field shares.
fn edit(input: &mut Input, key: KeyEvent, ctrl: bool) {
    match key.code {
        KeyCode::Char('u') if ctrl => input.clear(),
        KeyCode::Char(c) if !ctrl => input.insert(c.encode_utf8(&mut [0; 4])),
        KeyCode::Backspace => input.backspace(),
        KeyCode::Delete => input.delete(),
        KeyCode::Left => input.left(),
        KeyCode::Right => input.right(),
        KeyCode::Home => input.home(),
        KeyCode::End => input.end(),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

    use super::{App, JobKind, Screen, State, draw};
    use crate::jobs::queue::tests::outcome;
    use crate::jobs::worker;
    use crate::memory::File;
    use crate::settings;
    use crate::suggestions::{Target, suggest};

    fn app(name: &str) -> (App, PathBuf) {
        let dir = std::env::temp_dir().join(format!("wren-ui-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut app = App::open(&dir).expect("open");
        // The developer's own environment and .env must not matter here.
        for entry in &mut app.entries {
            entry.input.clear();
            entry.fixed = false;
        }
        app.notice = None;
        (app, dir)
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        app.key(KeyEvent::new(code, modifiers), false);
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("terminal");
        terminal
            .draw(|frame| draw::draw(frame, app))
            .expect("draws");
        terminal.backend().to_string()
    }

    #[test]
    fn a_question_and_its_answer_show_up_in_the_chat() {
        let (mut app, dir) = app("chat");
        app.screen = Screen::Chat;
        type_text(&mut app, "how full is the disk?");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);

        let chat = app.chat.expect("an open chat");
        assert!(app.message.text().is_empty());
        assert!(screen(&mut app, 100, 24).contains("Ctrl+R to start her"));

        app.queue.claim_next(JobKind::Ask).expect("claim");
        worker::log(
            &dir,
            chat,
            r#"tool shell {"command":"df -h","doing":"Checking the disk"}"#,
        );
        app.refresh();
        app.daemon = State::External;
        let shown = screen(&mut app, 100, 24);
        for part in ["● Checking the disk", "└ df -h", "working on 1 thing"] {
            assert!(shown.contains(part), "{shown}");
        }

        app.queue
            .finish(chat, &outcome("**40%** full"))
            .expect("finish");
        app.refresh();
        let shown = screen(&mut app, 100, 24);
        assert!(shown.contains("40% full"), "{shown}");
        assert!(!shown.contains("working on"), "{shown}");

        // The follow-up joins the same chat; Ctrl+N opens another one.
        type_text(&mut app, "in GB?");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!((app.chat, app.jobs.len()), (Some(chat), 2));
        press(&mut app, KeyCode::Char('n'), KeyModifiers::CONTROL);
        assert_eq!((app.chat, app.jobs.len()), (None, 0));
        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.chat, Some(chat));

        drop(app);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn investigate_starts_a_long_job() {
        let (mut app, dir) = app("investigate");
        app.screen = Screen::Chat;
        app.message.insert("/investigate");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(app.jobs.is_empty() && app.notice.is_some());

        app.message.insert(" slow builds");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.jobs[0].kind, JobKind::Investigate);
        assert_eq!(app.jobs[0].request, "slow builds");
        assert!(screen(&mut app, 100, 24).contains("You, to investigate"));

        drop(app);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn watches_are_added_and_removed() {
        let (mut app, dir) = app("watches");
        app.screen = Screen::Chat;
        app.message.insert("/watch is it up?");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.screen, Screen::Chat);
        assert!(matches!(app.notice, Some(Err(_))));

        app.message.clear();
        app.message.insert("/watch every 30m is it up?");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(app.screen, Screen::Watches);
        app.new_watch.insert("daily 08:00 backups fine?");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!((app.watches.len(), app.selected_watch), (2, 1));
        let shown = screen(&mut app, 100, 24);
        assert!(shown.contains("1. is it up? (every 30m)"), "{shown}");
        assert!(shown.contains("2. backups fine? (daily 08:00)"), "{shown}");

        // Any other key in between takes the question back.
        press(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(app.watches.len(), 2);
        press(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
        assert_eq!(app.watches.len(), 1);
        assert_eq!(app.watches[0].id, 2);

        drop(app);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn suggestions_are_judged_with_one_key() {
        let (mut app, dir) = app("memory");
        app.screen = Screen::Memory;
        for change in ["+ Lives in Springfield", "+ Hates mornings"] {
            suggest(&app.queue, &dir, &Target::Memory(File::User), change).expect("suggests");
        }
        app.refresh();
        let shown = screen(&mut app, 100, 24);
        assert!(shown.contains("Memory (2)"), "{shown}");
        assert!(shown.contains("+ Lives in Springfield"), "{shown}");

        press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert!(app.suggestions.is_empty());
        assert_eq!(File::User.load(&dir), "- Lives in Springfield\n");
        assert!(screen(&mut app, 100, 24).contains("- Lives in Springfield"));

        drop(app);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn only_the_last_enter_of_a_burst_sends() {
        let (mut app, dir) = app("paste");
        app.screen = Screen::Chat;
        let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
        let mut let_go = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let_go.kind = KeyEventKind::Release;

        app.handle(vec![
            key(KeyCode::Char('a')),
            key(KeyCode::Enter),
            Event::Key(let_go),
            key(KeyCode::Char('b')),
        ]);
        app.handle(vec![Event::Paste("c\r\nd".to_owned())]);
        assert_eq!(app.message.text(), "a\nbc\nd");
        assert!(app.jobs.is_empty());

        app.handle(vec![key(KeyCode::Enter), Event::Key(let_go)]);
        assert_eq!(app.jobs.len(), 1);

        drop(app);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn secrets_are_masked_and_replaced_as_a_whole() {
        let (mut app, dir) = app("secret");
        app.screen = Screen::Settings;
        app.paste("sk-old-secret-key\n");
        assert_eq!(app.entries[0].input.text(), "sk-old-secret-key");
        let shown = screen(&mut app, 100, 24);
        assert!(!shown.contains("old-secret"), "{shown}");

        press(&mut app, KeyCode::Down, KeyModifiers::NONE);
        press(&mut app, KeyCode::Up, KeyModifiers::NONE);
        press(&mut app, KeyCode::Left, KeyModifiers::NONE);
        assert_eq!(app.entries[0].input.text(), "sk-old-secret-key");
        app.paste("new");
        assert_eq!(app.entries[0].input.text(), "new");

        drop(app);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn incomplete_settings_are_not_saved() {
        let (mut app, dir) = app("incomplete");
        app.screen = Screen::Settings;
        type_text(&mut app, "key");
        press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL);
        assert!(matches!(&app.notice, Some(Err(error)) if error.contains("model")));
        assert!(!settings::file_path(&dir).exists());

        drop(app);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn starting_her_first_saves_what_is_on_the_screen() {
        let (mut app, dir) = app("unsaved");
        app.screen = Screen::Chat;
        app.entries[0].input.insert("key");
        assert!(app.unsaved());

        // Still incomplete: nothing starts, and the form shows why.
        press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert_eq!(app.screen, Screen::Settings);
        assert!(matches!(&app.notice, Some(Err(error)) if error.contains("model")));
        assert!(screen(&mut app, 100, 24).contains("Not saved yet"));
        assert!(screen(&mut app, 80, 24).contains("Spent today: $0.00 of"));

        // Another daemon holds the folder, so the test starts no real one.
        let lock = std::fs::File::create(dir.join("daemon.lock")).expect("lock file");
        lock.try_lock().expect("lock");
        app.entries[1].input.insert("model");
        press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        assert!(!app.unsaved());
        assert_eq!(settings::load(&settings::file_path(&dir)), app.effective());
        assert!(!screen(&mut app, 100, 24).contains("Not saved yet"));

        drop((app, lock));
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn leaving_the_settings_saves_them() {
        let (mut app, dir) = app("leaving");
        let lock = std::fs::File::create(dir.join("daemon.lock")).expect("lock file");
        lock.try_lock().expect("lock");
        app.screen = Screen::Settings;
        app.paste("new-key");

        // Incomplete: stays here and says why, until the change is undone.
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.screen, Screen::Settings);
        assert!(matches!(&app.notice, Some(Err(error)) if error.contains("Esc")));

        app.entries[1].input.insert("model");
        press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(app.screen, Screen::Chat);
        let saved = settings::load(&settings::file_path(&dir));
        assert_eq!(
            saved.get("WREN_API_KEY").map(String::as_str),
            Some("new-key")
        );

        drop((app, lock));
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn values_offered_from_dot_env_do_not_count_until_saved() {
        let (mut app, dir) = app("offered");
        let dot_env = dir.join("offered.env");
        std::fs::write(&dot_env, "WREN_API_KEY=k\nWREN_MODEL=m\n").expect("write");
        app.offer_dot_env(&dot_env);
        assert_eq!(app.effective().len(), 2);
        assert!(!app.ready());

        settings::save(&settings::file_path(&dir), &app.for_file()).expect("save");
        assert!(app.ready());

        drop(app);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }

    #[test]
    fn any_window_size_draws() {
        let (mut app, dir) = app("size");
        app.message.insert(&"long ".repeat(200));
        for (width, height) in [(1, 1), (5, 3), (30, 8), (76, 10), (200, 60)] {
            for shown in [
                Screen::Chat,
                Screen::Watches,
                Screen::Memory,
                Screen::Settings,
            ] {
                app.screen = shown;
                screen(&mut app, width, height);
            }
        }
        drop(app);
        std::fs::remove_dir_all(&dir).expect("clean up");
    }
}
