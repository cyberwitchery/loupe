//! The interface: a transcript, an input, and one status line. Keys go to the input or, after tab, to the transcript.

mod reader;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::clipboard::CopyToClipboard;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, KeyCode, KeyEvent, KeyModifiers,
    MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::crossterm::style::Print;
use ratatui::crossterm::terminal::{EnterAlternateScreen, enable_raw_mode};
use ratatui::layout::{Constraint, Layout, Position};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::agent::{Event, Turn};
use crate::cite::{self, Cite};
use crate::engagement::Engagement;
use crate::message::Call;
use crate::text::{self, Place, Row, clean};
use reader::{Do, Reader};

use crate::theme::{Theme, dim, ground, magenta, teal};

const MAX_INPUT_ROWS: usize = 8;
/// Rows of a running command's output, unless all details are shown.
const PRINTED_ROWS: usize = 6;
/// How long a question has to be on the screen before it can be answered with yes.
const READING_TIME: Duration = Duration::from_millis(500);
/// Rows per notch of the mouse wheel.
const WHEEL: isize = 3;

pub async fn run(
    engagement: &Engagement,
    asked: Vec<String>,
    theme: Theme,
    mut events: mpsc::UnboundedReceiver<Event>,
    turns: mpsc::UnboundedSender<Turn>,
) -> Result<()> {
    theme.apply();
    let mut terminal = ratatui::try_init()?;
    let _ = listen();
    // A crash would otherwise leave the terminal sending mouse events to the shell.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        ignore();
        hook(info);
    }));
    let mut keys = Keys::start();

    let mut app = App::new(engagement, asked);
    let mut stop: Option<oneshot::Sender<()>> = None;
    let mut answers: Option<mpsc::UnboundedSender<bool>> = None;
    let mut asides: HashMap<usize, oneshot::Sender<()>> = HashMap::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let result = loop {
        if let Err(e) = terminal.draw(|frame| app.draw(frame)) {
            break Err(e.into());
        }
        let action = tokio::select! {
            key = keys.events.recv() => match key {
                Some(key) => app.on_terminal(key),
                None => Action::Quit,
            },
            Some(event) = events.recv() => {
                app.on_event(event);
                // Take everything that is waiting, so a fast stream costs one redraw and not one per token.
                while let Ok(event) = events.try_recv() {
                    app.on_event(event);
                }
                Action::None
            }
            _ = tick.tick() => Action::None,
        };
        match action {
            Action::None => {}
            Action::Quit => break Ok(()),
            Action::Stop => {
                stop.take();
            }
            Action::Open(cite) => {
                // The editor needs the terminal, and the keyboard, for itself.
                keys.stop();
                ignore();
                ratatui::restore();
                let failure = edit(&cite).await;
                let back = enable_raw_mode()
                    .and_then(|()| execute!(std::io::stdout(), EnterAlternateScreen))
                    .and_then(|()| listen())
                    .and_then(|()| terminal.clear());
                if let Err(e) = back {
                    break Err(e.into());
                }
                keys = Keys::start();
                if let Some(text) = failure {
                    app.on_event(Event::Error(text));
                }
            }
            Action::Copy(text) => {
                if let Err(e) = copy(&text).await {
                    app.on_event(Event::Error(format!("cannot copy: {e:#}")));
                }
            }
            Action::Answer(allowed) => {
                if let Some(answers) = &answers {
                    let _ = answers.send(allowed);
                }
            }
            Action::Aside { id, prompt } => {
                let (tx, stop) = oneshot::channel();
                asides.insert(id, tx);
                // Nobody is asked in an aside.
                let answers = mpsc::unbounded_channel().1;
                if turns.send(Turn { prompt: Some(prompt), from: None, stop, answers, aside: Some(id) }).is_err() {
                    let event = Box::new(Event::Error("the model loop has ended; restart loupe".into()));
                    app.on_event(Event::Aside { id, event });
                }
            }
            Action::StopAside(id) => {
                asides.remove(&id);
            }
            Action::Submit { prompt, from } => {
                let (tx, rx) = oneshot::channel();
                stop = Some(tx);
                let (tx, asked) = mpsc::unbounded_channel();
                answers = Some(tx);
                if turns.send(Turn { prompt, from, stop: rx, answers: asked, aside: None }).is_err() {
                    app.on_event(Event::Error("the model loop has ended; restart loupe".into()));
                    app.on_event(Event::Done);
                }
            }
        }
    };
    ignore();
    ratatui::restore();
    result
}

/// Asks the terminal for pastes in one piece, and for the mouse: buttons, the wheel, and movement while a button is
/// down. crossterm would ask for all movement.
fn listen() -> std::io::Result<()> {
    execute!(std::io::stdout(), EnableBracketedPaste, Print("\x1b[?1000h\x1b[?1002h\x1b[?1006h"))
}

fn ignore() {
    let _ = execute!(std::io::stdout(), DisableMouseCapture, DisableBracketedPaste);
}

/// Copies through the terminal, except on macos, whose own terminal does not support that.
async fn copy(text: &str) -> Result<()> {
    if !cfg!(target_os = "macos") {
        return Ok(execute!(std::io::stdout(), CopyToClipboard::to_clipboard_from(text))?);
    }
    // Without this, pbcopy does not take the text for utf-8.
    let mut child =
        tokio::process::Command::new("/usr/bin/pbcopy").env("LC_CTYPE", "UTF-8").stdin(Stdio::piped()).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes()).await?;
    }
    anyhow::ensure!(child.wait().await?.success(), "pbcopy failed");
    Ok(())
}

/// Reads the terminal on a thread of its own, since reading blocks.
struct Keys {
    events: mpsc::UnboundedReceiver<event::Event>,
    ended: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Keys {
    fn start() -> Self {
        let (tx, events) = mpsc::unbounded_channel();
        let ended = Arc::new(AtomicBool::new(false));
        let end = ended.clone();
        let thread = std::thread::spawn(move || {
            while !end.load(Ordering::Relaxed) {
                match event::poll(Duration::from_millis(50)) {
                    Ok(false) => {}
                    Ok(true) => {
                        let Ok(event) = event::read() else { break };
                        if tx.send(event).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        Self { events, ended, thread: Some(thread) }
    }

    /// Returns once nothing reads the terminal any more.
    fn stop(&mut self) {
        self.ended.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Opens the place in $VISUAL or $EDITOR and waits for it. Returns what went wrong.
async fn edit(cite: &Cite) -> Option<String> {
    let set = |name| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let command = cite::editor(&set("VISUAL").or_else(|| set("EDITOR")).unwrap_or_default(), cite);
    match tokio::process::Command::new(&command[0]).args(&command[1..]).status().await {
        Ok(status) if status.success() => None,
        Ok(status) => Some(format!("{} ended with {status}", command[0])),
        Err(e) => Some(format!("cannot run {}: {e}", command[0])),
    }
}

#[derive(Debug, PartialEq)]
enum Action {
    None,
    Submit {
        prompt: Option<String>,
        from: Option<usize>,
    },
    Aside {
        id: usize,
        prompt: String,
    },
    StopAside(usize),
    Open(Cite),
    Copy(String),
    /// Whether the call that waits may run.
    Answer(bool),
    Stop,
    Quit,
}

#[derive(PartialEq)]
enum Kind {
    User,
    Thinking,
    Text,
    Tool {
        call: Call,
        /// The last it printed, while it runs.
        printed: String,
        output: Option<String>,
        failed: bool,
        /// Waits for the analyst's answer.
        asks: bool,
    },
    Notice,
    /// The model goes on from this summary.
    Summary,
    Error,
}

struct Item {
    kind: Kind,
    text: String,
    /// Where the log can be cut: before a question, or after the last call of a reply.
    at: Option<usize>,
    /// Shown the other way round than the detail setting says. For an answer: its source and not the rendered text.
    flipped: bool,
    /// Set apart from the calls or thoughts before it.
    gap: bool,
    /// Wrapped lines, valid for the width and detail setting they were made with.
    cache: Option<(usize, bool, Vec<Row>)>,
}

/// The item the analyst is on, and which of its citations.
#[derive(Default)]
struct Selection {
    item: usize,
    cites: Vec<Cite>,
    cite: usize,
    /// A rerun waits for enter.
    rerun: Option<usize>,
}

/// A question that will be asked again in a branch, once it is sent.
struct Edit {
    from: usize,
    /// What was in the input before.
    draft: Input,
}

/// A search through earlier questions, newest first.
struct Search {
    query: Input,
    /// Index of the question found.
    hit: Option<usize>,
}

struct App {
    /// For reading the target; made when it is first needed.
    reader: Option<Box<Reader>>,
    /// Whether that is on the screen.
    reading: bool,
    /// Shows the conversation for a question about a call, and goes back to reading after it.
    away: bool,
    /// Directory and name of the engagement.
    place: (PathBuf, String),
    /// What this session is about, as the first thing in the transcript.
    intro: String,
    /// Questions asked in this engagement, oldest first, each once.
    asked: Vec<String>,
    /// The one in the input, and the draft it replaced.
    recalled: Option<(usize, Input)>,
    search: Option<Search>,
    title: String,
    target: PathBuf,
    context: usize,
    items: Vec<Item>,
    input: Input,
    /// First visible transcript row; None follows the end.
    top: Option<usize>,
    /// Rows of transcript, and rows on screen, at the last draw.
    rows: (usize, usize),
    detail: bool,
    selection: Option<Selection>,
    /// The text marked with the mouse: where that began and where it is now.
    marked: Option<(Place, Place)>,
    /// Characters just copied.
    copied: Option<usize>,
    /// Scroll to the selection at the next draw.
    reveal: bool,
    edit: Option<Edit>,
    used: usize,
    running: Option<Instant>,
    /// Since when a call waits for an answer.
    asking: Option<Instant>,
    /// Whether the current request has produced anything yet.
    waiting: bool,
}

impl App {
    fn new(engagement: &Engagement, asked: Vec<String>) -> Self {
        let model = &engagement.model;
        let mut intro = format!(
            "target  {}\nmodel   {} @ {}, {}k context\nexec    {}",
            engagement.target.display(),
            model.name,
            model.url.host_str().unwrap_or("?"),
            model.context / 1000,
            engagement.exec.as_ref().map_or("off", |e| &e.image),
        );
        if !engagement.mcp.is_empty() {
            let names: Vec<&str> = engagement.mcp.keys().map(String::as_str).collect();
            intro.push_str(&format!("\nmcp     {}", names.join(", ")));
        }
        let mut app = Self {
            reader: None,
            reading: false,
            away: false,
            place: (engagement.dir.clone(), engagement.name.clone()),
            intro: intro.clone(),
            asked,
            recalled: None,
            search: None,
            title: format!("{} · {} @ {}", engagement.name, model.name, model.url.host_str().unwrap_or("?")),
            target: engagement.target.clone(),
            context: model.context,
            items: Vec::new(),
            input: Input::default(),
            top: None,
            rows: (0, 0),
            detail: false,
            selection: None,
            marked: None,
            copied: None,
            reveal: false,
            edit: None,
            used: 0,
            running: None,
            asking: None,
            waiting: false,
        };
        app.push(Kind::Notice, intro);
        app
    }

    fn push(&mut self, kind: Kind, text: String) {
        let after_work = matches!(self.items.last(), Some(Item { kind: Kind::Tool { .. } | Kind::Thinking, .. }));
        let gap = after_work && !matches!(kind, Kind::Tool { .. } | Kind::Thinking);
        self.items.push(Item { kind, text, at: None, flipped: false, gap, cache: None });
    }

    /// Adds streamed text to the last item if it is of the same kind.
    fn append(&mut self, kind: Kind, text: &str) {
        match self.items.last_mut() {
            Some(item) if item.kind == kind => {
                item.text.push_str(text);
                item.cache = None;
            }
            _ => self.push(kind, text.into()),
        }
    }

    fn on_event(&mut self, event: Event) {
        if let Some(reader) = &mut self.reader {
            reader.on_event(&event);
        }
        match event {
            Event::Thinking(_) | Event::Text(_) | Event::ToolStart(_) => self.waiting = false,
            Event::User { .. }
            | Event::ToolEnd { .. }
            | Event::ToolsDone { .. }
            | Event::Notice(_)
            | Event::Summary(_) => {
                self.waiting = true;
            }
            _ => {}
        }
        match event {
            Event::Reset => {
                self.items.clear();
                self.marked = None;
                self.selection = None;
                self.top = None;
                self.used = 0;
                self.push(Kind::Notice, self.intro.clone());
            }
            Event::User { text, at } => {
                self.push(Kind::User, text);
                self.mark(at);
            }
            Event::Thinking(t) => self.append(Kind::Thinking, &t),
            Event::Text(t) => self.append(Kind::Text, &t),
            Event::ToolStart(call) => {
                let summary = call.summary();
                self.push(
                    Kind::Tool { call, printed: String::new(), output: None, failed: false, asks: false },
                    summary,
                );
            }
            Event::Ask => self.ask(true),
            Event::ToolOutput(text) => {
                if let Some(Item { kind: Kind::Tool { printed, output: None, .. }, cache, .. }) = self.items.last_mut()
                {
                    (*printed, *cache) = (text, None);
                }
            }
            Event::ToolEnd { output, failed } => {
                self.ask(false);
                // A call that was stopped before it started has no open item, and nothing to show.
                if let Some(Item { kind: Kind::Tool { output: out @ None, failed: f, .. }, cache, .. }) =
                    self.items.last_mut()
                {
                    (*out, *f, *cache) = (Some(output), failed, None);
                }
            }
            Event::ToolsDone { at } => self.mark(at),
            Event::Usage { prompt, output } => self.used = prompt + output,
            // Opening a session a few times without asking anything would otherwise pile up the same line.
            Event::Notice(t) if self.items.last().is_some_and(|i| i.kind == Kind::Notice && i.text == t) => {}
            Event::Notice(t) => self.push(Kind::Notice, t),
            Event::Summary(t) => self.push(Kind::Summary, t),
            Event::Error(t) => self.push(Kind::Error, t),
            Event::Done => {
                self.running = None;
                self.ask(false);
            }
            Event::Aside { .. } => {}
        }
    }

    fn ask(&mut self, waits: bool) {
        // What the analyst decides on is in the conversation.
        if waits {
            self.away |= std::mem::take(&mut self.reading);
        } else if std::mem::take(&mut self.away) {
            self.reading = true;
        }
        self.asking = waits.then(Instant::now);
        if let Some(Item { kind: Kind::Tool { asks, .. }, cache, .. }) = self.items.last_mut() {
            (*asks, *cache) = (waits, None);
        }
    }

    fn mark(&mut self, at: usize) {
        if let Some(item) = self.items.last_mut() {
            item.at = Some(at);
        }
    }

    fn on_terminal(&mut self, event: event::Event) -> Action {
        match event {
            event::Event::Key(key) if key.is_press() || key.is_repeat() => self.on_key(key),
            event::Event::Paste(text) if self.reading => {
                if let Some(reader) = &mut self.reader {
                    reader.on_paste(&text.replace("\r\n", "\n").replace('\r', "\n"));
                }
                Action::None
            }
            event::Event::Paste(text) => {
                self.selection = None;
                let text = text.replace("\r\n", "\n").replace('\r', "\n");
                match &mut self.search {
                    Some(search) => {
                        search.query.insert(&text.replace('\n', " "));
                        self.find(None);
                    }
                    None => self.input.insert(&text),
                }
                Action::None
            }
            event::Event::Mouse(mouse) => self.on_mouse(mouse),
            event::Event::Resize(..) => {
                self.marked = None;
                Action::None
            }
            _ => Action::None,
        }
    }

    /// Opens the files, or the place given.
    fn read(&mut self, cite: Option<&Cite>) {
        if self.reader.is_none() {
            match Reader::new(&self.target, &self.place.0, &self.place.1) {
                Ok(reader) => self.reader = Some(Box::new(reader)),
                Err(e) => {
                    self.push(Kind::Error, format!("cannot show the files: {e:#}"));
                    return;
                }
            }
        }
        if let Some(reader) = &mut self.reader {
            if let Some(cite) = cite {
                reader.show(cite);
            }
            self.reading = true;
        }
    }

    fn act(&mut self, act: Do) -> Action {
        match act {
            Do::Nothing => Action::None,
            Do::Close => {
                self.reading = false;
                Action::None
            }
            Do::Ask { id, prompt } => Action::Aside { id, prompt },
            Do::Stop(id) => Action::StopAside(id),
            Do::Open(cite) => Action::Open(cite),
            Do::Copy(text) => self.copy(text),
        }
    }

    fn on_mouse(&mut self, mouse: MouseEvent) -> Action {
        if let (true, Some(reader)) = (self.reading, &mut self.reader) {
            let act = reader.on_mouse(mouse);
            return self.act(act);
        }
        let (row, height) = (mouse.row as usize, self.rows.1);
        match mouse.kind {
            MouseEventKind::ScrollUp => self.scroll(-WHEEL),
            MouseEventKind::ScrollDown => self.scroll(WHEEL),
            MouseEventKind::Down(MouseButton::Left) => {
                self.copied = None;
                let place = self.place(&mouse);
                self.marked = (row < height).then_some((place, place));
            }
            MouseEventKind::Drag(MouseButton::Left) if self.marked.is_some() => {
                // At the edges the text moves along, so more can be marked than fits the screen.
                if row == 0 {
                    self.scroll(-1);
                } else if row >= height {
                    self.scroll(1);
                }
                let place = self.place(&mouse);
                self.marked = self.marked.map(|(start, _)| (start, place));
            }
            MouseEventKind::Up(MouseButton::Left) => {
                let text = match self.marked {
                    Some((a, b)) if a != b => text::copy(self.all_rows(), a.min(b), a.max(b)),
                    // The place of a click below the text is in its last row.
                    Some((place, _)) if row < self.rows.0 => {
                        self.marked = None;
                        let cite = self.all_rows().nth(place.0).and_then(|row| row.cite(place.1));
                        return cite.map_or(Action::None, |cite| Action::Open(cite.clone()));
                    }
                    _ => String::new(),
                };
                if !text.is_empty() {
                    return self.copy(text);
                }
                self.marked = None;
            }
            _ => {}
        }
        Action::None
    }

    fn all_rows(&self) -> impl Iterator<Item = &Row> {
        self.items.iter().filter_map(|i| i.cache.as_ref()).flat_map(|(_, _, rows)| rows)
    }

    /// Where in the transcript the mouse is.
    fn place(&self, mouse: &MouseEvent) -> Place {
        let (total, height) = self.rows;
        let end = total.saturating_sub(height);
        let row = self.top.map_or(end, |t| t.min(end)) + (mouse.row as usize).min(height.saturating_sub(1));
        (row.min(total.saturating_sub(1)), mouse.column as usize)
    }

    fn copy(&mut self, text: String) -> Action {
        self.copied = Some(text.chars().count());
        Action::Copy(text)
    }

    fn on_key(&mut self, key: KeyEvent) -> Action {
        self.marked = None;
        self.copied = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let page = self.rows.1.saturating_sub(2).max(1) as isize;
        // These work in both places.
        match key.code {
            KeyCode::Char('c') if ctrl && self.running.is_some() && !self.reading => return Action::Stop,
            KeyCode::Char(c @ ('y' | 'n')) if ctrl && self.asking.is_some() => {
                // Too soon to have been read: the key was held down, or pressed twice for the question before.
                if c == 'y' && self.asking.is_some_and(|since| since.elapsed() < READING_TIME) {
                    return Action::None;
                }
                self.ask(false);
                return Action::Answer(c == 'y');
            }
            KeyCode::Char('t') if ctrl => {
                self.away = false;
                if self.reading {
                    self.reading = false;
                } else {
                    self.read(None);
                }
                return Action::None;
            }
            _ if self.reading && self.reader.is_some() => {
                let act = self.reader.as_mut().map_or(Do::Nothing, |reader| reader.on_key(key));
                return self.act(act);
            }
            KeyCode::Char('o') if ctrl => {
                self.detail = !self.detail;
                self.items.iter_mut().for_each(|i| i.flipped = false);
                self.reveal = self.selection.is_some();
                return Action::None;
            }
            KeyCode::PageUp => {
                self.scroll(-page);
                return Action::None;
            }
            KeyCode::PageDown => {
                self.scroll(page);
                return Action::None;
            }
            KeyCode::Char('r') if ctrl => {
                self.selection = None;
                let older = self.search.as_ref().and_then(|s| s.hit);
                self.search.get_or_insert_with(|| Search { query: Input::default(), hit: None });
                self.find(older);
                return Action::None;
            }
            _ => {}
        }
        if self.search.is_some() {
            self.on_search_key(key);
            return Action::None;
        }
        if self.selection.is_some() {
            return self.on_transcript_key(key);
        }
        match key.code {
            KeyCode::Tab => self.select(self.items.len().saturating_sub(1)),
            KeyCode::Char('c') if ctrl => {
                if self.input.text.is_empty() {
                    return Action::Quit;
                }
                self.input = Input::default();
                self.recalled = None;
            }
            // Never stops the model: a question about a call can take the screen while esc is on its way to the files.
            KeyCode::Esc => {
                self.away = false;
                if let Some(edit) = self.edit.take() {
                    self.input = edit.draft;
                    self.recalled = None;
                }
            }
            KeyCode::Char('d') if ctrl && self.input.text.is_empty() => return Action::Quit,
            KeyCode::Enter if !alt && !key.modifiers.contains(KeyModifiers::SHIFT) => return self.submit(),
            KeyCode::Up => {
                if !self.input.up() {
                    self.recall_older();
                }
            }
            KeyCode::Down => {
                if !self.input.down() {
                    self.recall_newer();
                }
            }
            _ => self.input.on_key(key),
        }
        Action::None
    }

    /// While a turn runs, enter does nothing and the draft stays where it is.
    fn submit(&mut self) -> Action {
        if self.running.is_some() || self.input.text.trim().is_empty() {
            return Action::None;
        }
        let prompt = std::mem::take(&mut self.input).text;
        self.recalled = None;
        self.asked.retain(|a| *a != prompt);
        self.asked.push(prompt.clone());
        let mut from = None;
        if let Some(edit) = self.edit.take() {
            from = Some(edit.from);
            self.input = edit.draft;
        }
        self.begin(Some(prompt), from)
    }

    fn recall_older(&mut self) {
        let at = self.recalled.as_ref().map_or(self.asked.len(), |(at, _)| *at);
        if let Some(at) = at.checked_sub(1) {
            self.recall(at);
        }
    }

    /// Puts an earlier question in the input. The draft from before the first one is kept.
    fn recall(&mut self, at: usize) {
        let recalled = Input::with(&self.asked[at]);
        let before = std::mem::replace(&mut self.input, recalled);
        let draft = self.recalled.take().map_or(before, |(_, draft)| draft);
        self.recalled = Some((at, draft));
    }

    /// After the newest question comes the draft again.
    fn recall_newer(&mut self) {
        let Some((at, draft)) = self.recalled.take() else { return };
        if let Some(text) = self.asked.get(at + 1) {
            self.input = Input::with(text);
            self.recalled = Some((at + 1, draft));
        } else {
            self.input = draft;
        }
    }

    /// Finds the newest match, or the next one older than `before`. If there is none, the last hit stays.
    fn find(&mut self, before: Option<usize>) {
        let Some(search) = &mut self.search else { return };
        let query = &search.query.text;
        // A capital letter in the query makes case count.
        let exact = query.chars().any(char::is_uppercase);
        let matches = |text: &String| if exact { text.contains(query) } else { text.to_lowercase().contains(query) };
        let found = match query.is_empty() {
            true => None,
            false => self.asked[..before.unwrap_or(self.asked.len())].iter().rposition(matches),
        };
        search.hit = found.or(before);
    }

    fn on_search_key(&mut self, key: KeyEvent) {
        let Some(search) = &mut self.search else { return };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.search = None,
            KeyCode::Char('c' | 'g') if ctrl => self.search = None,
            KeyCode::Enter | KeyCode::Tab | KeyCode::Right | KeyCode::Up | KeyCode::Down => {
                let hit = search.hit;
                self.search = None;
                if let Some(at) = hit {
                    self.recall(at);
                }
            }
            KeyCode::Backspace => {
                search.query.backspace();
                self.find(None);
            }
            KeyCode::Char('u') if ctrl => {
                search.query = Input::default();
                self.find(None);
            }
            KeyCode::Char(c) if !ctrl => {
                search.query.insert(c.encode_utf8(&mut [0; 4]));
                self.find(None);
            }
            _ => {}
        }
    }

    fn begin(&mut self, prompt: Option<String>, from: Option<usize>) -> Action {
        self.running = Some(Instant::now());
        self.waiting = true;
        self.selection = None;
        self.top = None;
        Action::Submit { prompt, from }
    }

    fn select(&mut self, item: usize) {
        let Some(found) = self.items.get(item) else { return };
        let cites = match &found.kind {
            Kind::Tool { call, output, .. } => cite::of_call(&self.target, call, output.as_deref().unwrap_or_default()),
            _ => cite::find(&self.target, &found.text),
        };
        self.selection = Some(Selection { item, cites, cite: 0, rerun: None });
        self.reveal = true;
    }

    fn on_transcript_key(&mut self, key: KeyEvent) -> Action {
        let Some(selection) = &mut self.selection else { return Action::None };
        let item = selection.item;
        let cites = selection.cites.len();
        if let (Some(at), KeyCode::Enter) = (selection.rerun.take(), key.code) {
            return self.begin(None, Some(at));
        }
        match key.code {
            KeyCode::Tab | KeyCode::Esc | KeyCode::Char('i' | 'q') => {
                self.selection = None;
                self.top = None;
            }
            KeyCode::Up | KeyCode::Char('k') => self.select(item.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.select(item + 1),
            KeyCode::Home | KeyCode::Char('g') => self.select(0),
            KeyCode::End | KeyCode::Char('G') => self.select(self.items.len() - 1),
            KeyCode::Left | KeyCode::Char('h') if cites > 0 => selection.cite = (selection.cite + cites - 1) % cites,
            KeyCode::Right | KeyCode::Char('l') if cites > 0 => selection.cite = (selection.cite + 1) % cites,
            KeyCode::Enter | KeyCode::Char(' ') => {
                self.items[item].flipped ^= true;
                self.reveal = true;
            }
            KeyCode::Char('o') => {
                if let Some(cite) = selection.cites.get(selection.cite) {
                    return Action::Open(cite.clone());
                }
            }
            KeyCode::Char('v') => {
                if let Some(cite) = selection.cites.get(selection.cite).cloned() {
                    self.read(Some(&cite));
                }
            }
            KeyCode::Char('y') => {
                let item = &self.items[item];
                let text = match &item.kind {
                    Kind::Tool { output: Some(output), .. } => format!("{}\n{output}", item.text),
                    _ => item.text.clone(),
                };
                return self.copy(text.trim_end().to_owned());
            }
            KeyCode::Char('e') if self.running.is_none() => {
                if let Item { kind: Kind::User, at: Some(at), text, .. } = &self.items[item] {
                    let question = Input::with(text);
                    let previous = std::mem::replace(&mut self.input, question);
                    // Going from one question to another keeps the draft from before the first.
                    let draft = self.edit.take().map_or(previous, |e| e.draft);
                    self.edit = Some(Edit { from: *at, draft });
                    self.recalled = None;
                    self.selection = None;
                }
            }
            // Asks first: this letter may be text that was meant for the input.
            KeyCode::Char('r') if self.running.is_none() => {
                let at = self.rerun_point(item);
                if let Some(selection) = &mut self.selection {
                    selection.rerun = at;
                }
            }
            _ => {}
        }
        Action::None
    }

    /// Where the log has to be cut so that the model does again what the item shows. For a question that is right
    /// after it, for a call after the last one of the same reply, and otherwise before the reply.
    fn rerun_point(&self, item: usize) -> Option<usize> {
        let after = |i: &Item| match i.kind {
            Kind::User => i.at.map(|at| at + 1),
            Kind::Tool { .. } => i.at,
            _ => None,
        };
        match self.items.get(item)?.kind {
            Kind::Tool { .. } => {
                self.items[item..].iter().take_while(|i| matches!(i.kind, Kind::Tool { .. })).find_map(after)
            }
            _ => self.items[..=item].iter().rev().find_map(after),
        }
    }

    fn scroll(&mut self, by: isize) {
        let end = self.rows.0.saturating_sub(self.rows.1);
        let top = self.top.unwrap_or(end).saturating_add_signed(by);
        self.top = (top < end).then_some(top);
    }

    fn draw(&mut self, frame: &mut Frame) {
        let width = frame.area().width as usize;
        if let (true, Some(reader)) = (self.reading, &mut self.reader) {
            let [area, status] = Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(frame.area());
            reader.draw(frame, area, width as u16);
            let working = self.running.map(|since| format!("conversation working {}s · ", since.elapsed().as_secs()));
            let copied = self.copied.map(|n| format!("copied {n} characters · "));
            let text = copied.or(working).unwrap_or_default() + &reader.status();
            frame.render_widget(Line::styled(clean(&text), dim()), status);
            return;
        }
        let inner = width.saturating_sub(2).max(1);
        let (field, mark) = self.search.as_ref().map_or((&self.input, "› "), |s| (&s.query, "? "));
        let (input, cursor) = field.layout(inner);
        let shown = input.len().min(MAX_INPUT_ROWS);
        let mut hit = match &self.search {
            Some(Search { hit: Some(at), .. }) => text::plain(&self.asked[*at], Span::raw("  "), dim(), width),
            Some(search) if !search.query.text.is_empty() => {
                text::plain("no such question", Span::raw("  "), dim(), width)
            }
            _ => Vec::new(),
        };
        hit.truncate(MAX_INPUT_ROWS);
        let [transcript, rule, input_area, status] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(1),
            Constraint::Length((shown + hit.len()) as u16),
            Constraint::Length(1),
        ])
        .areas(frame.area());

        let detail = self.detail;
        for item in &mut self.items {
            item.wrap(width, detail, &self.target);
        }
        let height = transcript.height as usize;
        let total = self.all_rows().count();
        let end = total.saturating_sub(height);
        let selected = self.selection.as_ref().map(|s| {
            let count = |i: &Item| i.cache.as_ref().map_or(0, |(_, _, rows)| rows.len());
            let start: usize = self.items[..s.item].iter().map(count).sum();
            start..start + count(&self.items[s.item])
        });
        let mut top = self.top.map_or(end, |t| t.min(end));
        if let (true, Some(rows)) = (std::mem::take(&mut self.reveal), &selected) {
            // Show the end if it fits, but the start in any case.
            top = top.max(rows.end.saturating_sub(height)).min(rows.start).min(end);
            self.top = (top < end).then_some(top);
        }
        let marked = self.marked.filter(|(a, b)| a != b).map(|(a, b)| (a.min(b), a.max(b)));
        let show = |(i, row): (usize, &Row)| match marked {
            Some((from, to)) if (from.0..=to.0).contains(&i) => row.highlight(text::columns(i, from, to)),
            _ => row.line.clone(),
        };
        let mut visible: Vec<Line> = self.all_rows().enumerate().skip(top).take(height).map(show).collect();
        for (i, line) in visible.iter_mut().enumerate() {
            if selected.as_ref().is_some_and(|rows| rows.contains(&(top + i)))
                && let Some(mark) = line.spans.first_mut()
            {
                *mark = Span::styled("▌ ", teal());
            }
        }
        self.rows = (total, height);
        // One by one, because a paragraph would end a row's background where its text ends.
        for (line, area) in visible.into_iter().zip(transcript.rows()) {
            frame.render_widget(line, area);
        }

        // The rule names the session, so that a long status line cannot push it off the screen.
        let used = format!("{:.1}k/{}k", self.used as f64 / 1000.0, self.context / 1000);
        let title = clean(&format!("── {} · {used} ", self.title));
        // The input lights up when it is the analyst's turn.
        let turn = match (self.asking, self.running) {
            (Some(_), _) => magenta(),
            (None, Some(_)) => dim(),
            (None, None) => teal(),
        };
        frame.render_widget(Line::styled(title + &"─".repeat(width), turn), rule);

        let first = (cursor.1 + 1).saturating_sub(shown);
        let rows: Vec<Line> = input[first..first + shown]
            .iter()
            .enumerate()
            .map(|(i, row)| {
                let mark = if first + i == 0 { mark } else { "  " };
                Line::from(vec![Span::styled(mark, turn), Span::raw(row.clone())])
            })
            .chain(hit.into_iter().map(|row| row.line))
            .collect();
        frame.render_widget(Paragraph::new(rows), input_area);
        let x = (input_area.x + 2 + cursor.0 as u16).min(frame.area().right().saturating_sub(1));
        frame.set_cursor_position(Position::new(x, input_area.y + (cursor.1 - first) as u16));

        let running = self.running.map(|since| {
            let doing = if self.waiting { "waiting for the model" } else { "working" };
            format!("{doing} {}s", since.elapsed().as_secs())
        });
        let state = match (&self.selection, running) {
            _ if self.asking.is_some() => {
                let name = match self.items.last() {
                    Some(Item { kind: Kind::Tool { call, .. }, .. }) => &call.name,
                    _ => "this call",
                };
                format!(" may {name} run? ctrl-y allows it · ctrl-n refuses · ctrl-c stops")
            }
            _ if self.copied.is_some() => format!("copied {} characters", self.copied.unwrap_or(0)),
            _ if self.search.is_some() => "ctrl-r finds an older one · enter takes it · esc cancels".into(),
            (Some(selection), running) => self.browsing(selection, running),
            (None, Some(running)) => format!("{running} · ctrl-c stops"),
            (None, None) if self.edit.is_some() => "editing a question · enter branches from here · esc cancels".into(),
            (None, None) => "↑ recalls · ctrl-r searches · tab selects · ctrl-t files · ctrl-c quits".into(),
        };
        let more = if top < end { format!("{} rows below · ", end - top) } else { String::new() };
        let text = clean(&format!("{more}{state}"));
        let bar = magenta().add_modifier(Modifier::REVERSED | Modifier::BOLD);
        frame.render_widget(Line::styled(text, if self.asking.is_some() { bar } else { dim() }), status);
    }

    /// What can be done with the selected item.
    fn browsing(&self, selection: &Selection, running: Option<String>) -> String {
        if selection.rerun.is_some() {
            return "rerun from here in a branch? enter does, any other key does not".into();
        }
        let item = &self.items[selection.item];
        let mut parts = Vec::new();
        if let Some(cite) = selection.cites.get(selection.cite) {
            let of = selection.cites.len();
            let which = if of > 1 { format!(" ({}/{of} ←→)", selection.cite + 1) } else { String::new() };
            parts.push(format!("v reads, o edits {}{which}", cite.label));
        }
        if matches!(item.kind, Kind::Tool { .. } | Kind::Thinking | Kind::Summary) {
            parts.push(if item.flipped != self.detail { "enter closes" } else { "enter shows" }.into());
        }
        if item.kind == Kind::Text {
            parts.push(if item.flipped { "enter renders" } else { "enter shows source" }.into());
        }
        parts.push("y copies".into());
        if let Some(running) = running {
            parts.push(format!("{running} · ctrl-c stops"));
        } else {
            if item.kind == Kind::User && item.at.is_some() {
                parts.push("e edits".into());
            }
            if self.rerun_point(selection.item).is_some() {
                parts.push("r reruns".into());
            }
        }
        parts.push("tab goes back".into());
        parts.join(" · ")
    }
}

impl Item {
    fn wrap(&mut self, width: usize, detail: bool, target: &Path) {
        let detail = detail != self.flipped;
        if self.cache.as_ref().is_some_and(|(w, d, _)| (*w, *d) == (width, detail)) {
            return;
        }
        let rendered = self.kind == Kind::Text && !self.flipped;
        let mut rows = if rendered { text::markdown(&self.text, width) } else { Vec::new() };
        let mut block = |text: &str, mark: &'static str, mark_style: Style, style: Style| {
            rows.extend(text::plain(text, Span::styled(mark, mark_style), style, width));
        };
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let thought = dim().add_modifier(Modifier::ITALIC);
        match &self.kind {
            Kind::User => block(self.text.trim_end(), "› ", teal(), bold),
            Kind::Text if rendered => {}
            Kind::Text => block(self.text.trim(), "  ", dim(), Style::new()),
            Kind::Thinking if detail => block(self.text.trim(), "~ ", dim(), thought),
            Kind::Thinking => {
                block(&format!("thought, {} words", self.text.split_whitespace().count()), "~ ", dim(), thought)
            }
            Kind::Notice => block(&self.text, "| ", dim(), dim()),
            Kind::Summary => {
                block("the conversation so far was summarized", "| ", dim(), dim());
                if detail {
                    rows.extend(text::markdown(&self.text, width));
                }
            }
            Kind::Error => block(&self.text, "! ", magenta(), magenta()),
            Kind::Tool { call, asks: true, .. } => {
                // All of it, and easy to read: this is what the analyst decides on.
                let mut part = |text: &str, name: &str, style: Style| {
                    let start = rows.len();
                    rows.extend(text::plain(text, Span::raw("  "), Style::new(), width));
                    rows[start].paint(clean(name).width(), style);
                };
                part(&call.name, &call.name, magenta().add_modifier(Modifier::BOLD));
                for (name, value) in call.args() {
                    part(&format!("{name}: {value}"), name, teal());
                }
                for row in &mut rows {
                    row.line.spans[0] = Span::styled("▌ ", magenta());
                }
            }
            Kind::Tool { call, printed, output, failed, .. } => {
                let result = match output {
                    None => String::new(),
                    // An error is short and explains what the model does next, so it is always shown.
                    Some(out) if *failed && !detail => format!(" → {}", out.trim_end()),
                    Some(out) => format!(" → {} lines", out.lines().count()),
                };
                let mark = if *failed { magenta() } else { teal() };
                let room = width.saturating_sub(2);
                let shown = if detail {
                    self.text.clone()
                } else {
                    text::cut(&self.text, room.saturating_sub(result.width()).max(room / 2))
                };
                block(&(shown + &result), "▸ ", mark, dim());
                rows[0].paint(clean(&call.name).width(), mark);
                match output {
                    Some(out) if detail => rows.extend(text::plain(out.trim_end(), Span::raw("  "), dim(), width)),
                    None if !printed.is_empty() => {
                        let mut last = text::plain(printed.trim_end(), Span::raw("  "), dim(), width);
                        let more = if detail { 0 } else { last.len().saturating_sub(PRINTED_ROWS) };
                        rows.extend(last.drain(more..));
                    }
                    _ => {}
                }
            }
        }
        text::link(&mut rows, target, self.kind == Kind::Text);
        if self.kind == Kind::User {
            rows.iter_mut().for_each(|row| row.shade(ground()));
        }
        if self.gap {
            rows.insert(0, Row::default());
        }
        // Consecutive tool calls and thoughts read as one block.
        if matches!(self.kind, Kind::User | Kind::Text | Kind::Error | Kind::Notice | Kind::Summary) {
            rows.push(Row::default());
        }
        self.cache = Some((width, detail, rows));
    }
}

/// The text being typed. `at` is a byte offset on a character boundary.
#[derive(Default)]
struct Input {
    text: String,
    at: usize,
}

impl Input {
    /// With the cursor at the end.
    fn with(text: &str) -> Self {
        Self { text: text.into(), at: text.len() }
    }

    /// The keys that edit, which every input has.
    fn on_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('a') if ctrl => self.home(),
            KeyCode::Char('e') if ctrl => self.end(),
            KeyCode::Char('u') if ctrl => self.delete_to_line_start(),
            KeyCode::Char('w') if ctrl => self.delete_word(),
            KeyCode::Char('j') if ctrl => self.insert("\n"),
            KeyCode::Enter => self.insert("\n"),
            KeyCode::Left => self.left(),
            KeyCode::Right => self.right(),
            KeyCode::Home => self.home(),
            KeyCode::End => self.end(),
            KeyCode::Backspace if alt => self.delete_word(),
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete(),
            KeyCode::Char(c) if !ctrl && !alt => self.insert(c.encode_utf8(&mut [0; 4])),
            _ => {}
        }
    }

    /// Moves to the same column of the line above. Returns false if there is none.
    fn up(&mut self) -> bool {
        let column = self.column();
        let start = self.at;
        self.home();
        if self.at == 0 {
            self.at = start;
            return false;
        }
        self.at -= 1;
        self.home();
        self.advance(column);
        true
    }

    fn down(&mut self) -> bool {
        let Some(next) = self.text[self.at..].find('\n') else { return false };
        let column = self.column();
        self.at += next + 1;
        self.advance(column);
        true
    }

    fn column(&self) -> usize {
        self.text[..self.at].chars().rev().take_while(|c| *c != '\n').count()
    }

    fn advance(&mut self, column: usize) {
        self.at +=
            self.text[self.at..].chars().take(column).take_while(|c| *c != '\n').map(char::len_utf8).sum::<usize>();
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.at, text);
        self.at += text.len();
    }

    fn left(&mut self) {
        self.at -= self.text[..self.at].chars().next_back().map_or(0, char::len_utf8);
    }

    fn right(&mut self) {
        self.at += self.text[self.at..].chars().next().map_or(0, char::len_utf8);
    }

    fn home(&mut self) {
        self.at = self.text[..self.at].rfind('\n').map_or(0, |i| i + 1);
    }

    fn end(&mut self) {
        self.at = self.text[self.at..].find('\n').map_or(self.text.len(), |i| self.at + i);
    }

    fn delete_back_to(&mut self, start: usize) {
        self.text.replace_range(start..self.at, "");
        self.at = start;
    }

    fn backspace(&mut self) {
        let end = self.at;
        self.left();
        self.text.replace_range(self.at..end, "");
    }

    fn delete(&mut self) {
        let start = self.at;
        self.right();
        self.delete_back_to(start);
    }

    fn delete_to_line_start(&mut self) {
        let end = self.at;
        self.home();
        self.text.replace_range(self.at..end, "");
    }

    fn delete_word(&mut self) {
        let before = self.text[..self.at].trim_end();
        let start = before.char_indices().rev().find(|(_, c)| c.is_whitespace()).map_or(0, |(i, c)| i + c.len_utf8());
        self.delete_back_to(start);
    }

    /// The rows to show, and the cursor's column and row in them. Rows break at the width, not at words, so the
    /// cursor never jumps while typing.
    fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let mut rows = vec![String::new()];
        let (mut column, mut cursor) = (0, (0, 0));
        for (i, c) in self.text.char_indices() {
            let shown = if c == '\n' { String::new() } else { clean(c.encode_utf8(&mut [0; 4])) };
            let w: usize = shown.chars().map(|c| c.width().unwrap_or(0)).sum();
            if column + w > width && column > 0 {
                rows.push(String::new());
                column = 0;
            }
            if i == self.at {
                cursor = (column, rows.len() - 1);
            }
            if c == '\n' {
                rows.push(String::new());
                column = 0;
            } else {
                rows[..].last_mut().expect("there is always a row").push_str(&shown);
                column += w;
            }
        }
        if self.at == self.text.len() {
            if column >= width {
                rows.push(String::new());
                column = 0;
            }
            cursor = (column, rows.len() - 1);
        }
        (rows, cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn app() -> App {
        App {
            reader: None,
            reading: false,
            away: false,
            place: ("/nonexistent".into(), "acme".into()),
            intro: "intro".into(),
            asked: Vec::new(),
            recalled: None,
            search: None,
            title: "acme · m @ host".into(),
            target: "/nonexistent".into(),
            context: 32_768,
            items: Vec::new(),
            input: Input::default(),
            top: None,
            rows: (0, 0),
            detail: false,
            selection: None,
            marked: None,
            copied: None,
            reveal: false,
            edit: None,
            used: 0,
            running: None,
            asking: None,
            waiting: false,
        }
    }

    fn screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = buffer.content().chunks(width as usize);
        rows.map(|r| r.iter().map(|c| c.symbol()).collect::<String>().trim_end().to_owned() + "\n").collect()
    }

    fn key(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Action {
        app.on_key(KeyEvent::new(code, modifiers))
    }

    fn ask(app: &mut App, text: &str) -> Action {
        app.input.insert(text);
        key(app, KeyCode::Enter, KeyModifiers::NONE)
    }

    #[test]
    fn a_turn_from_question_to_answer() {
        let mut app = app();
        assert_eq!(ask(&mut app, "is it safe?"), Action::Submit { prompt: Some("is it safe?".into()), from: None });
        app.on_event(Event::User { text: "is it safe?".into(), at: 1 });
        assert!(screen(&mut app, 60, 12).contains("waiting for the model 0s"));
        app.on_event(Event::Thinking("let me ".into()));
        app.on_event(Event::Thinking("look".into()));
        app.on_event(Event::ToolStart(read("a.py")));
        app.on_event(Event::ToolEnd { output: "1\tsecret line\n".into(), failed: false });
        app.on_event(Event::Text("no, see ".into()));
        app.on_event(Event::Text("a.py:1".into()));
        app.on_event(Event::Done);
        let s = screen(&mut app, 60, 12);
        assert!(s.contains("› is it safe?") && s.contains("~ thought, 3 words"), "{s}");
        assert!(s.contains("▸ read path=a.py → 1 lines") && s.contains("no, see a.py:1"), "{s}");
        assert!(!s.contains("secret line"));
        key(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
        assert!(screen(&mut app, 60, 12).contains("secret line"));
    }

    fn read(path: &str) -> Call {
        Call { id: String::new(), name: "read".into(), args: serde_json::json!({"path": path}) }
    }

    /// Entries: 0 session, 1 question, 2 request, 3 reply, 4 and 5 calls, 6 request, 7 answer, 8 question, 9 request,
    /// 10 answer.
    fn conversation() -> App {
        let mut app = app();
        for event in [
            Event::User { text: "one".into(), at: 1 },
            Event::Thinking("hm".into()),
            Event::ToolStart(read("a.py")),
            Event::ToolEnd { output: "alpha".into(), failed: false },
            Event::ToolStart(read("b.py")),
            Event::ToolEnd { output: "beta".into(), failed: false },
            Event::ToolsDone { at: 6 },
            Event::Text("answer one".into()),
            Event::User { text: "two".into(), at: 8 },
            Event::Text("answer two".into()),
        ] {
            app.on_event(event);
        }
        app
    }

    fn press(app: &mut App, keys: &str) -> Action {
        let mut last = Action::None;
        for c in keys.chars() {
            let code = if c == '\t' { KeyCode::Tab } else { KeyCode::Char(c) };
            last = key(app, code, KeyModifiers::NONE);
        }
        last
    }

    #[test]
    fn rerun_points() {
        let app = conversation();
        let points: Vec<_> = (0..app.items.len()).map(|i| app.rerun_point(i)).collect();
        assert_eq!(points, [2, 2, 6, 6, 6, 9, 9].map(Some));
    }

    #[test]
    fn one_result_opens_on_its_own() {
        let mut app = conversation();
        press(&mut app, "\tggjj ");
        let s = screen(&mut app, 60, 20);
        assert!(s.contains("alpha") && !s.contains("beta") && s.contains("▌ read path=a.py"), "{s}");
        press(&mut app, " ");
        assert!(!screen(&mut app, 60, 20).contains("alpha"));
    }

    #[test]
    fn rerunning_and_editing_a_question() {
        let mut app = conversation();
        app.input.insert("draft");
        assert_eq!(press(&mut app, "\tkkresult"), Action::None, "text in the wrong place must not rerun");
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        app.input = Input::with("draft");
        press(&mut app, "\tkkr");
        assert!(screen(&mut app, 80, 20).contains("rerun from here"));
        let rerun = key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(rerun, Action::Submit { prompt: None, from: Some(6) });
        app.on_event(Event::Done);
        assert_eq!(press(&mut app, "\tge"), Action::None);
        assert_eq!(app.input.text, "one");
        assert!(screen(&mut app, 80, 20).contains("enter branches"));
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.input.text, "draft");
        press(&mut app, "\tge");
        assert_eq!(ask(&mut app, " more"), Action::Submit { prompt: Some("one more".into()), from: Some(1) });
        assert_eq!(app.input.text, "draft");
        app.on_event(Event::Reset);
        screen(&mut app, 80, 20);
    }

    fn with_history() -> App {
        let mut app = app();
        app.asked = ["check the Parser", "two\nlines", "check names"].map(String::from).to_vec();
        app.input.insert("draft");
        app
    }

    #[test]
    fn up_and_down_recall_questions() {
        let mut app = with_history();
        let mut seen = Vec::new();
        for code in [KeyCode::Up, KeyCode::Up, KeyCode::Up, KeyCode::Up, KeyCode::Up] {
            key(&mut app, code, KeyModifiers::NONE);
            seen.push((app.input.text.clone(), app.input.at));
        }
        // The third press only moves up within the question of two lines.
        let expected = [
            ("check names", 11),
            ("two\nlines", 9),
            ("two\nlines", 3),
            ("check the Parser", 16),
            ("check the Parser", 16),
        ];
        assert_eq!(seen, expected.map(|(t, at)| (t.to_string(), at)));
        for _ in 0..4 {
            key(&mut app, KeyCode::Down, KeyModifiers::NONE);
        }
        assert_eq!(app.input.text, "draft");

        app.input = Input::default();
        ask(&mut app, "check the Parser");
        assert_eq!(app.asked, ["two\nlines", "check names", "check the Parser"]);
    }

    #[test]
    fn reverse_search() {
        let mut app = with_history();
        let search = |app: &mut App| key(app, KeyCode::Char('r'), KeyModifiers::CONTROL);
        search(&mut app);
        press(&mut app, "check");
        assert!(screen(&mut app, 80, 12).contains("? check\n  check names"));
        search(&mut app);
        assert!(screen(&mut app, 80, 12).contains("? check\n  check the Parser"));
        search(&mut app);
        assert!(screen(&mut app, 80, 12).contains("check the Parser"), "the oldest hit stays");
        assert_eq!(key(&mut app, KeyCode::Enter, KeyModifiers::NONE), Action::None);
        assert_eq!(app.input.text, "check the Parser");
        key(&mut app, KeyCode::Down, KeyModifiers::NONE);
        assert_eq!(app.input.text, "two\nlines");

        app = with_history();
        search(&mut app);
        press(&mut app, "parser");
        assert_eq!(app.search.as_ref().unwrap().hit, Some(0));
        press(&mut app, "X");
        assert!(screen(&mut app, 80, 12).contains("no such question"));
        key(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(app.input.text, "draft");
    }

    #[test]
    fn nothing_branches_while_the_model_works() {
        let mut app = conversation();
        ask(&mut app, "three");
        press(&mut app, "\tgr");
        assert_eq!(key(&mut app, KeyCode::Enter, KeyModifiers::NONE), Action::None);
        press(&mut app, "e");
        assert!(app.edit.is_none());
        assert_eq!(key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL), Action::Stop);
    }

    #[test]
    fn the_selection_stays_in_view() {
        let mut app = app();
        for i in 0..30 {
            app.on_event(Event::User { text: format!("question {i}."), at: i });
        }
        press(&mut app, "\t");
        for i in (0..30).rev() {
            let s = screen(&mut app, 80, 8);
            assert!(s.contains(&format!("▌ question {i}.")), "{i}: {s}");
            press(&mut app, "k");
        }
        press(&mut app, "G");
        assert!(screen(&mut app, 80, 8).contains("▌ question 29."));
    }

    #[test]
    fn enter_and_escape_keep_the_draft_while_running() {
        let mut app = app();
        ask(&mut app, "one");
        assert_eq!(ask(&mut app, "two"), Action::None);
        assert_eq!(app.input.text, "two");
        assert_eq!(key(&mut app, KeyCode::Esc, KeyModifiers::NONE), Action::None);
        app.on_event(Event::Done);
        assert_eq!(key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL), Action::None);
        assert_eq!(key(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL), Action::Quit);
    }

    #[test]
    fn scrolling_up_holds_still_while_text_arrives() {
        let mut app = app();
        app.on_event(Event::Text((0..50).map(|i| format!("row {i}\n")).collect()));
        assert!(screen(&mut app, 80, 10).contains("row 49"));
        key(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
        let before = screen(&mut app, 80, 10);
        assert!(before.contains("rows below"), "{before}");
        app.on_event(Event::Text("row 50\nrow 51".into()));
        assert_eq!(before.lines().next(), screen(&mut app, 80, 10).lines().next());
        for _ in 0..3 {
            key(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
        }
        assert!(screen(&mut app, 80, 10).contains("row 51"));
    }

    #[test]
    fn a_summary_opens_on_its_line() {
        let mut app = app();
        app.on_event(Event::Summary("a.rs:1 is **fine**".into()));
        assert!(screen(&mut app, 80, 20).contains("was summarized") && !screen(&mut app, 80, 20).contains("is fine"));
        app.items[0].flipped = true;
        assert!(screen(&mut app, 80, 20).contains("a.rs:1 is fine"));
    }

    #[test]
    fn esc_for_the_files_does_not_stop_the_model() {
        let mut app = app();
        app.running = Some(Instant::now());
        app.reading = true;
        app.on_event(Event::ToolStart(Call { id: String::new(), name: "note".into(), args: serde_json::json!({}) }));
        app.on_event(Event::Ask);
        assert_eq!(app.on_key(KeyCode::Esc.into()), Action::None);
        assert!(app.asking.is_some());
        app.on_event(Event::ToolEnd { output: "ok".into(), failed: false });
        assert!(!app.reading);
        assert_eq!(app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)), Action::Stop);
    }

    #[test]
    fn a_running_command_shows_the_last_it_printed() {
        let mut app = app();
        let call = Call { id: String::new(), name: "exec".into(), args: serde_json::json!({"command": "make"}) };
        app.on_event(Event::ToolStart(call));
        let lines: Vec<String> = (1..=9).map(|n| format!("step {n}")).collect();
        app.on_event(Event::ToolOutput("old".into()));
        app.on_event(Event::ToolOutput(lines.join("\n")));
        let s = screen(&mut app, 60, 20);
        assert!(s.contains("step 9") && s.contains("step 4") && !s.contains("step 3") && !s.contains("old"), "{s}");
        app.on_event(Event::ToolEnd { output: "step 1\n[exit 0]\n".into(), failed: false });
        let s = screen(&mut app, 60, 20);
        assert!(s.contains("→ 2 lines") && !s.contains("step"), "{s}");
    }

    #[test]
    fn a_repeated_notice_is_shown_once() {
        let mut app = app();
        for text in ["resumed", "resumed", "stopped", "resumed"] {
            app.on_event(Event::Notice(text.into()));
        }
        assert_eq!(app.items.len(), 3);
    }

    fn mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) -> Action {
        let event = MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
        app.on_terminal(event::Event::Mouse(event))
    }

    #[test]
    fn the_wheel_scrolls_and_leaves_the_input_alone() {
        let mut app = with_history();
        app.on_event(Event::Text((0..50).map(|n| format!("line {n}\n")).collect()));
        assert!(screen(&mut app, 40, 13).contains("line 49"));
        mouse(&mut app, MouseEventKind::ScrollUp, 0, 0);
        assert!(!screen(&mut app, 40, 13).contains("line 48"));
        mouse(&mut app, MouseEventKind::ScrollDown, 0, 0);
        assert!(screen(&mut app, 40, 13).contains("line 49"));
        assert_eq!(app.input.text, "draft");
    }

    #[test]
    fn marking_text_copies_it_without_layout() {
        let mut app = app();
        app.on_event(Event::Text("some **bold** words that wrap\n\n- item".into()));
        assert!(screen(&mut app, 20, 12).starts_with("  some bold words\n  that wrap\n\n  - item\n"));
        let (down, drag, up) = (
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        );
        // From the end to the start, and beginning in the margin.
        mouse(&mut app, down, 7, 3);
        mouse(&mut app, drag, 0, 0);
        assert_eq!(mouse(&mut app, up, 0, 0), Action::Copy("some bold words that wrap\n\n- item".into()));
        assert!(screen(&mut app, 40, 12).contains("copied 33 characters"));

        mouse(&mut app, down, 4, 0);
        assert_eq!(mouse(&mut app, up, 4, 0), Action::None, "a click is not a selection");
        press(&mut app, "\t");
        assert_eq!(press(&mut app, "y"), Action::Copy("some **bold** words that wrap\n\n- item".into()));
        key(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert!(screen(&mut app, 40, 12).contains("**bold**"));
    }

    #[test]
    fn a_call_is_allowed_on_purpose() {
        let mut app = app();
        app.running = Some(Instant::now());
        let ctrl = |app: &mut App, c| key(app, KeyCode::Char(c), KeyModifiers::CONTROL);
        assert_eq!(ctrl(&mut app, 'y'), Action::None);
        let args = serde_json::json!({"title": "x\u{202e}"});
        app.on_event(Event::ToolStart(Call { id: "1".into(), name: "db_add".into(), args }));
        app.on_event(Event::Ask);
        let shown = screen(&mut app, 80, 12);
        assert!(shown.contains("▌ db_add\n▌ title: x<U+202E>\n") && shown.contains("may db_add run?"), "{shown}");
        // Text is still text, and yes only counts once the question could be read.
        press(&mut app, "y");
        assert_eq!(app.input.text, "y");
        assert_eq!(ctrl(&mut app, 'y'), Action::None);
        app.asking = Instant::now().checked_sub(READING_TIME);
        assert_eq!(ctrl(&mut app, 'y'), Action::Answer(true));
        assert_eq!(ctrl(&mut app, 'y'), Action::None, "one answer for one question");
        app.on_event(Event::Ask);
        assert_eq!(ctrl(&mut app, 'n'), Action::Answer(false));
        assert!(!screen(&mut app, 80, 12).contains("▌"));
    }

    #[test]
    fn a_selected_answer_keeps_its_words() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.py"), "x").unwrap();
        let mut app = app();
        app.target = tmp.path().canonicalize().unwrap();
        app.on_event(Event::Text("see a.py for it".into()));
        press(&mut app, "\t");
        assert!(screen(&mut app, 40, 12).contains("▌ see a.py for it"));
    }

    #[test]
    fn a_long_call_is_one_row_until_it_is_opened() {
        let mut app = app();
        let args = serde_json::json!({"command": format!("one\n{} last", "word ".repeat(40))});
        app.on_event(Event::ToolStart(Call { id: "1".into(), name: "exec".into(), args }));
        app.on_event(Event::ToolEnd { output: "a\nb".into(), failed: false });
        let s = screen(&mut app, 40, 20);
        assert!(s.contains("▸ exec command=one word word … → 2 lines\n"), "{s}");
        key(&mut app, KeyCode::Char('o'), KeyModifiers::CONTROL);
        let s = screen(&mut app, 40, 20);
        assert!(s.contains(" last ") && s.contains("\n  a\n  b\n"), "{s}");
    }

    #[test]
    fn the_input_shows_whose_turn_it_is() {
        let mut app = app();
        // The styles of the prompt and of the last cell of the status line.
        let look = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
            terminal.draw(|f| app.draw(f)).unwrap();
            let buffer = terminal.backend().buffer();
            (Some(buffer[(0, 10)].fg), buffer[(79, 11)].modifier.contains(Modifier::REVERSED))
        };
        assert_eq!(look(&mut app), (teal().fg, false));
        app.running = Some(Instant::now());
        app.on_event(Event::ToolStart(read("a.py")));
        assert_eq!(look(&mut app), (dim().fg, false));
        app.on_event(Event::Ask);
        assert_eq!(look(&mut app), (magenta().fg, true));
        app.on_event(Event::Done);
        assert_eq!(look(&mut app), (teal().fg, false));
    }

    #[test]
    fn clicking_a_file_opens_it() {
        let tmp = tempfile::tempdir().unwrap();
        let mut app = app();
        app.target = tmp.path().canonicalize().unwrap();
        std::fs::write(app.target.join("a.rs"), "").unwrap();
        app.on_event(Event::Text("in a.rs:7 and b.rs:7".into()));
        screen(&mut app, 40, 13);
        let mut click = |column, row| {
            mouse(&mut app, MouseEventKind::Down(MouseButton::Left), column, row);
            mouse(&mut app, MouseEventKind::Up(MouseButton::Left), column, row)
        };
        assert!(matches!(click(6, 0), Action::Open(cite) if cite.line == Some(7)));
        for (column, row) in [(3, 0), (17, 0), (6, 1), (6, 5), (6, 12)] {
            assert_eq!(click(column, row), Action::None, "{column} {row}");
        }
    }

    #[test]
    fn marking_beyond_the_edge_scrolls() {
        let mut app = app();
        app.on_event(Event::Text((0..30).map(|n| format!("line {n}\n")).collect()));
        screen(&mut app, 40, 13);
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 2, 5);
        for _ in 0..10 {
            mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 2, 0);
        }
        let Action::Copy(text) = mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 2, 0) else { panic!() };
        assert_eq!(text.lines().count(), 16);
    }

    #[test]
    fn editing() {
        let mut input = Input::default();
        input.insert("häl lo\nwörld");
        input.left();
        input.backspace();
        assert_eq!(input.text, "häl lo\nwörd");
        input.home();
        input.delete();
        assert_eq!(input.text, "häl lo\nörd");
        input.backspace();
        input.delete_word();
        assert_eq!((input.text.as_str(), input.at), ("häl örd", 5));
        input.end();
        assert_eq!(input.layout(4), (vec!["häl ".into(), "örd".into()], (3, 1)));
    }

    #[test]
    fn draws_in_a_tiny_terminal() {
        let mut app = app();
        app.input.insert("日本\nlong input here");
        app.on_event(Event::Text("日本".into()));
        for (w, h) in [(1, 1), (2, 3), (5, 2)] {
            screen(&mut app, w, h);
        }
    }
}
