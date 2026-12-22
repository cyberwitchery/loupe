//! Reading the target: a tree of its files that shows what was examined, and the code with the model in the margin.

use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;
use std::sync::LazyLock;

use anyhow::Result;
use ratatui::Frame;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use regex::Regex;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{Input, WHEEL};
use crate::agent::Event;
use crate::cite::Cite;
use crate::coverage::{Coverage, Shown, Tally, percent};
use crate::log::Log;
use crate::message::Call;
use crate::reading::{Entry, Note, Reading, Region};
use crate::text::{self, clean, cut};
use crate::theme::{dim, ground, magenta, teal};

/// From this width on, the margin is beside the code and not below it.
const WIDE: u16 = 140;
const MAX_FOUND: usize = 500;
/// How many places of a search the model is told about.
const MAX_TOLD: usize = 40;

const HELP: &str = "\
↑ ↓         move
shift-↑ ↓   select lines, also J K or the mouse
s           select the block, again for the one around it
← →         choose a name on the line
m           mark as read, or take that back
n           next line you have not read
c           who calls this? again to ask the model
d           where is this defined?
b           try to break an assumption
a           ask anything about these lines
o           open in your editor
backspace   back to where you came from
esc         back to the files
ctrl-c      stop the last question
ctrl-t      back to the conversation";

/// What the rest of the interface has to do.
#[derive(Debug, PartialEq)]
pub enum Do {
    Nothing,
    Close,
    /// A question for an aside of its own.
    Ask {
        id: usize,
        prompt: String,
    },
    /// Ends an aside.
    Stop(usize),
    Open(Cite),
    Copy(String),
}

/// A row of the tree.
struct Node {
    depth: usize,
    name: String,
    /// The file, or the path of a directory.
    file: Result<usize, String>,
    tally: Tally,
}

/// The code on the screen. Lines are counted from 0.
struct Code {
    file: usize,
    line: usize,
    /// The other end of the selection.
    from: Option<usize>,
    top: usize,
    /// Which name on the line is chosen; None takes the likeliest.
    word: Option<usize>,
}

enum Asks {
    Break,
    Anything,
}

struct Prompt {
    asks: Asks,
    region: Region,
    input: Input,
}

/// A question on its way.
struct Pending {
    id: usize,
    region: Region,
    question: String,
    answer: String,
    /// The call that runs or ran last.
    call: Option<Call>,
}

struct Hit {
    file: usize,
    line: usize,
    defines: bool,
    inside: Option<String>,
}

/// Where a name occurs.
struct Found {
    name: String,
    hits: Vec<Hit>,
    at: usize,
    /// Hits in vendored or generated files, which are not listed.
    uncounted: usize,
    more: bool,
}

/// What a click in the margin leads to.
#[derive(Clone)]
enum Spot {
    Hit(usize),
    Row(Box<text::Row>),
}

/// A row of the margin.
type Beside = (text::Row, Option<Spot>);

pub struct Reader {
    coverage: Coverage,
    store: Reading,
    notes: Vec<Note>,
    nodes: Vec<Node>,
    closed: BTreeSet<String>,
    at: usize,
    /// First visible row of the tree.
    top: usize,
    code: Option<Code>,
    trail: Vec<(usize, usize)>,
    prompt: Option<Prompt>,
    pending: Vec<Pending>,
    /// How many questions were asked, which numbers the next one.
    asked: usize,
    found: Option<Found>,
    /// How far the open note is scrolled.
    note_top: usize,
    help: bool,
    message: Option<String>,
    call: Option<Call>,
    body: Rect,
    margin: Rect,
    /// The line at each row of the code, and what is at each row of the margin.
    code_rows: Vec<usize>,
    spots: Vec<Option<Spot>>,
}

/// The name that a line defines. This goes by the look of the line, in many languages at once.
fn defines(line: &str) -> Option<&str> {
    static WORDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r#"^\s*(?:(?:pub(?:\([^)]*\))?|async|unsafe|const|static|export|default|public|private|protected|final|abstract|override|inline|virtual|extern(?:\s+"[^"]*")?)\s+)*(?:fn|def|func|function|class|struct|enum|trait|interface|type|mod|module|macro_rules!|defn|defmodule)\s+(?:\([^)]*\)\s*)?([A-Za-z_$][\w$]*)"#,
        )
        .unwrap()
    });
    // A function in the manner of C, where only the return type tells.
    static TYPED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z_][\w\s*&<>,:]*[\s*&]([A-Za-z_]\w*)\s*\([^;]*$").unwrap());
    let found = WORDS.captures(line).or_else(|| TYPED.captures(line))?;
    found.get(1).map(|m| m.as_str())
}

fn names(line: &str) -> Vec<Range<usize>> {
    static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z_][A-Za-z0-9_]*").unwrap());
    NAME.find_iter(line).map(|m| m.range()).collect()
}

fn indent(line: &str) -> usize {
    line.chars().take_while(|c| c.is_whitespace()).map(|c| if c == '\t' { 4 } else { 1 }).sum()
}

/// The definition around a line, going by indentation.
fn around(lines: &[String], line: usize) -> Option<usize> {
    let mut least = indent(lines.get(line)?);
    for at in (0..line).rev() {
        let text = &lines[at];
        if text.trim().is_empty() || indent(text) >= least {
            continue;
        }
        least = indent(text);
        if text.trim_start().starts_with(')') {
            // The end of the arguments, which start on a line that is indented like this one.
            least += 1;
            continue;
        }
        if defines(text).is_some() {
            return Some(at);
        }
    }
    None
}

/// The lines of a definition, with the comments and attributes above it.
fn block(lines: &[String], start: usize) -> (usize, usize) {
    let own = indent(&lines[start]);
    let mut end = start;
    for (at, text) in lines.iter().enumerate().skip(start + 1).filter(|(_, l)| !l.trim().is_empty()) {
        let closes = text.trim_start().starts_with(['}', ')', ']']) || text.trim() == "end";
        // A line such as `) -> Result {` closes the arguments and not the block.
        let goes_on = closes && text.trim_end().ends_with(['{', ':', '(']);
        if indent(text) > own || goes_on || indent(text) == own && text.trim() == "{" {
            end = at;
            continue;
        }
        if closes && indent(text) == own {
            end = at;
        }
        break;
    }
    let above = |l: &String| {
        let l = l.trim_start();
        ["#", "//", "/*", "*", "@", "--", ";"].iter().any(|mark| l.starts_with(mark))
    };
    let first = (0..start).rev().take_while(|at| above(&lines[*at])).last().unwrap_or(start);
    (first, end)
}

/// The lines around this one up to blank ones.
fn paragraph(lines: &[String], line: usize) -> (usize, usize) {
    let full = |at: &usize| !lines[*at].trim().is_empty();
    let first = (0..line).rev().take_while(full).last().unwrap_or(line);
    let last = (line + 1..lines.len()).take_while(full).last().unwrap_or(line);
    (first, last)
}

fn glyph(shown: Shown) -> char {
    match shown {
        Shown::Read => '█',
        Shown::Output => '▒',
        Shown::Hit => '░',
        Shown::No => '·',
    }
}

/// A file from its start to its end. A cell takes the middle of what its lines have, so that a single line cannot
/// make a part look read, and shows if there is anything at all.
fn bar(levels: &[Shown], width: usize) -> String {
    let cells = width.min(levels.len());
    let cell = |i: usize| {
        let mut part = levels[i * levels.len() / cells..(i + 1) * levels.len() / cells].to_vec();
        part.sort_unstable();
        let most = part[(part.len() - 1) / 2];
        glyph(if most == Shown::No && part.last() > Some(&Shown::No) { Shown::Hit } else { most })
    };
    (0..cells).map(cell).collect()
}

/// The shares of a directory, whose files have no order that would mean anything.
fn shares(parts: &[(usize, Shown)], of: usize, width: usize) -> String {
    let mut out = String::new();
    for (lines, shown) in parts {
        let cells = (lines * width).checked_div(of).unwrap_or(0).max(usize::from(*lines > 0));
        out.extend(std::iter::repeat_n(glyph(*shown), cells.min(width.saturating_sub(out.chars().count()))));
    }
    let rest = width - out.chars().count();
    out.extend(std::iter::repeat_n(glyph(Shown::No), if of > 0 { rest } else { 0 }));
    out
}

fn fill(text: &str, width: usize) -> String {
    let text = cut(text, width);
    let space = width.saturating_sub(text.width());
    text + &" ".repeat(space)
}

impl Reader {
    pub fn new(target: &Path, dir: &Path, name: &str) -> Result<Self> {
        let store = Reading::new(dir, name);
        let entries = store.load()?;
        let coverage = Coverage::of(target, &Log::calls(dir, name)?, &entries);
        let notes = entries.into_iter().filter_map(|e| if let Entry::Note(note) = e { Some(note) } else { None });
        let mut reader = Self {
            coverage,
            store,
            notes: notes.collect(),
            nodes: Vec::new(),
            closed: BTreeSet::new(),
            at: 0,
            top: 0,
            code: None,
            trail: Vec::new(),
            prompt: None,
            pending: Vec::new(),
            asked: 0,
            found: None,
            note_top: 0,
            help: false,
            message: None,
            call: None,
            body: Rect::default(),
            margin: Rect::default(),
            code_rows: Vec::new(),
            spots: Vec::new(),
        };
        reader.plant();
        Ok(reader)
    }

    /// Builds the tree anew.
    fn plant(&mut self) {
        let mut order: Vec<usize> = (0..self.coverage.files.len()).collect();
        // Sorts by parts of the path, so that a directory stays in one piece.
        order.sort_by(|a, b| self.coverage.files[*a].path.split('/').cmp(self.coverage.files[*b].path.split('/')));
        let mut nodes: Vec<Node> = Vec::new();
        let mut open: Vec<(String, usize)> = Vec::new();
        for file in order {
            let found = &self.coverage.files[file];
            let tally = found.tally();
            let parts: Vec<&str> = found.path.split('/').collect();
            let (name, dirs) = parts.split_last().expect("a path has a last part");
            let same =
                open.iter().zip(dirs).take_while(|((path, _), dir)| path.rsplit('/').next() == Some(dir)).count();
            open.truncate(same);
            for depth in same..dirs.len() {
                let path = dirs[..=depth].join("/");
                open.push((path.clone(), nodes.len()));
                nodes.push(Node { depth, name: format!("{}/", dirs[depth]), file: Err(path), tally: Tally::default() });
            }
            if found.uncounted.is_none() {
                open.iter().for_each(|(_, at)| nodes[*at].tally += tally);
            }
            nodes.push(Node { depth: dirs.len(), name: (*name).into(), file: Ok(file), tally });
        }
        // What is below a closed directory is left out only now, since its lines count for it.
        let mut hidden = None;
        nodes.retain(|node| {
            if hidden.is_some_and(|depth| node.depth > depth) {
                return false;
            }
            hidden = matches!(&node.file, Err(path) if self.closed.contains(path)).then_some(node.depth);
            true
        });
        self.nodes = nodes;
        self.at = self.at.min(self.nodes.len().saturating_sub(1));
    }

    pub fn on_event(&mut self, event: &Event) {
        match event {
            Event::ToolStart(call) => self.call = Some(call.clone()),
            Event::ToolEnd { output, .. } => {
                if let Some(call) = self.call.take() {
                    self.examined(&call, output);
                }
            }
            Event::Aside { id, event } => {
                if let Some(at) = self.pending.iter().position(|p| p.id == *id) {
                    self.on_answer(at, event);
                }
            }
            _ => {}
        }
    }

    fn examined(&mut self, call: &Call, output: &str) {
        self.coverage.add(call, output);
        self.plant();
    }

    fn on_answer(&mut self, at: usize, event: &Event) {
        let pending = &mut self.pending[at];
        match event {
            Event::ToolStart(call) => {
                pending.answer.clear();
                pending.call = Some(call.clone());
            }
            Event::ToolEnd { output, .. } => {
                if let Some(call) = pending.call.clone() {
                    self.examined(&call, output);
                }
            }
            Event::Text(text) => pending.answer.push_str(text),
            Event::Error(text) => {
                self.message = Some(text.clone());
                self.pending.remove(at);
            }
            Event::Done => {
                let Pending { region, question, answer, .. } = self.pending.remove(at);
                if answer.trim().is_empty() {
                    self.message = Some(format!("the model gave no answer to: {question}"));
                    return;
                }
                let note = Note { region, question, answer: answer.trim().into() };
                self.keep(&Entry::Note(note.clone()));
                self.notes.push(note);
            }
            _ => {}
        }
    }

    /// Ends the question asked last. Half an answer does not become a note.
    fn stop(&mut self) -> Do {
        let Some(pending) = self.pending.pop() else {
            self.message = Some("no question is open; ctrl-c in the conversation (ctrl-t) stops the work there".into());
            return Do::Nothing;
        };
        self.message = Some("stopped; nothing was noted".into());
        Do::Stop(pending.id)
    }

    fn keep(&mut self, entry: &Entry) {
        if let Err(e) = self.store.add(entry) {
            self.message = Some(format!("not saved: {e:#}"));
        }
    }

    /// Shows a place that a text names.
    pub fn show(&mut self, cite: &Cite) {
        if let Some(file) = self.coverage.file(&cite.path.display().to_string()) {
            self.plant();
            self.go(file, cite.line.unwrap_or(1).saturating_sub(1));
        }
    }

    fn go(&mut self, file: usize, line: usize) {
        if let Some(code) = &self.code {
            self.trail.push((code.file, code.line));
        }
        self.enter(file, line);
    }

    fn enter(&mut self, file: usize, line: usize) {
        let line = line.min(self.coverage.files[file].lines.len().saturating_sub(1));
        self.code = Some(Code { file, line, from: None, top: line.saturating_sub(8), word: None });
        if let Some(at) = self.nodes.iter().position(|n| n.file == Ok(file)) {
            self.at = at;
        }
        self.found = None;
        self.note_top = 0;
    }

    /// The selected lines, or the one with the cursor.
    fn region(&self) -> Option<Region> {
        let code = self.code.as_ref()?;
        let file = &self.coverage.files[code.file];
        let other = code.from.unwrap_or(code.line);
        let (first, last) = (code.line.min(other), code.line.max(other));
        let lines = file.lines.get(first..=last)?.to_vec();
        Some(Region { path: file.path.clone(), from: first + 1, lines })
    }

    /// The chosen name on the line: the one picked, else the one defined here, else the first that is called.
    fn name(&self) -> Option<(Range<usize>, String)> {
        let code = self.code.as_ref()?;
        let line = clean(self.coverage.files[code.file].lines.get(code.line)?);
        let all = names(&line);
        let at = code.word.unwrap_or_else(|| {
            let defined = defines(&line).and_then(|name| all.iter().position(|r| &line[r.clone()] == name));
            let called = || {
                let flow = ["if", "for", "while", "match", "switch", "return", "fn", "catch"];
                all.iter().position(|r| line[r.end..].starts_with(['(', '!']) && !flow.contains(&&line[r.clone()]))
            };
            defined.or_else(called).unwrap_or(0)
        });
        let range = all.get(at.min(all.len().checked_sub(1)?))?.clone();
        Some((range.clone(), line[range].to_owned()))
    }

    fn search(&self, name: &str) -> Found {
        let mut found = Found { name: name.into(), hits: Vec::new(), at: 0, uncounted: 0, more: false };
        let Ok(word) = Regex::new(&format!(r"\b{}\b", regex::escape(name))) else { return found };
        for (file, of) in self.coverage.files.iter().enumerate() {
            for (line, text) in of.lines.iter().enumerate().filter(|(_, l)| word.is_match(l)) {
                if of.uncounted.is_some() {
                    found.uncounted += 1;
                } else if found.hits.len() == MAX_FOUND {
                    found.more = true;
                } else {
                    let inside = around(&of.lines, line).and_then(|at| defines(&of.lines[at])).map(str::to_owned);
                    found.hits.push(Hit { file, line, defines: defines(text) == Some(name), inside });
                }
            }
        }
        found.hits.sort_by_key(|hit| !hit.defines);
        found
    }

    fn label(&self, hit: &Hit) -> String {
        format!("{}:{}", self.coverage.files[hit.file].path, hit.line + 1)
    }

    fn ask(&mut self, region: Region, question: String, prompt: String) -> Do {
        self.prompt = None;
        self.found = None;
        let id = self.asked;
        self.asked += 1;
        self.note_top = 0;
        let prompt = format!(
            "This is an aside. The work above goes on without you, so answer only this. I am reading {}. {prompt}\n\nThe \
             answer goes into a narrow margin beside the code, so keep it to a few sentences and cite path:line.",
            region.label()
        );
        self.pending.push(Pending { id, region, question, answer: String::new(), call: None });
        Do::Ask { id, prompt }
    }

    fn ask_callers(&mut self) -> Do {
        let (Some(found), Some(region)) = (&self.found, self.region()) else { return Do::Nothing };
        let place = |hit: &Hit| {
            let inside = hit.inside.as_ref().map_or_else(String::new, |name| format!(" in {name}"));
            format!("- {}{inside}{}", self.label(hit), if hit.defines { ", which defines it" } else { "" })
        };
        let places: Vec<String> = found.hits.iter().take(MAX_TOLD).map(place).collect();
        let more =
            if found.hits.len() > MAX_TOLD || found.more { "\n- and more, which you have to search for" } else { "" };
        let prompt = format!(
            "Who calls `{0}`? A search for the name finds:\n{1}{more}\nOpen these places. Tell the real callers from \
             lines that only share the name, and say for each what it passes in and whether an attacker could control \
             that. Also say how `{0}` could be reached without its name showing up in a search.",
            found.name,
            places.join("\n")
        );
        let question = format!("who calls {}?", found.name);
        self.ask(region, question, prompt)
    }

    fn send(&mut self) -> Do {
        let Some(Prompt { asks, region, input }) = &self.prompt else { return Do::Nothing };
        let (text, region) = (input.text.trim().to_owned(), region.clone());
        match asks {
            Asks::Anything if text.is_empty() => Do::Nothing,
            Asks::Anything => self.ask(region, text.clone(), text),
            Asks::Break => {
                let (question, what) = if text.is_empty() {
                    (
                        "break its weakest assumption".into(),
                        "Find the weakest assumption that these lines make, and try to break it.".into(),
                    )
                } else {
                    (format!("break: {text}"), format!("Try to break this assumption: {text}"))
                };
                let prompt = format!(
                    "{what}\nDo not argue about it, try it: write an input or a small program that would break it, and \
                     run that with exec if you have it. Show what you ran and what came out. Then say in the first \
                     sentence of your answer whether it broke, held, or could not be tested, and why."
                );
                self.ask(region, question, prompt)
            }
        }
    }

    pub fn on_paste(&mut self, text: &str) {
        if let Some(prompt) = &mut self.prompt {
            prompt.input.insert(text);
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Do {
        self.message = None;
        if self.prompt.is_some() {
            return self.on_prompt_key(key);
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return if key.code == KeyCode::Char('c') { self.stop() } else { Do::Nothing };
        }
        if key.code == KeyCode::Char('?') {
            self.help ^= true;
            return Do::Nothing;
        }
        if self.code.is_some() { self.on_code_key(key) } else { self.on_tree_key(key) }
    }

    fn on_prompt_key(&mut self, key: KeyEvent) -> Do {
        let Some(Prompt { input, .. }) = &mut self.prompt else { return Do::Nothing };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => return self.send(),
            KeyCode::Esc => self.prompt = None,
            KeyCode::Char('c') if ctrl => self.prompt = None,
            _ => input.on_key(key),
        }
        Do::Nothing
    }

    fn on_tree_key(&mut self, key: KeyEvent) -> Do {
        let last = self.nodes.len().saturating_sub(1);
        let page = (self.body.height as usize).max(2) - 1;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Do::Close,
            KeyCode::Up | KeyCode::Char('k') => self.at = self.at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => self.at = (self.at + 1).min(last),
            KeyCode::PageUp => self.at = self.at.saturating_sub(page),
            KeyCode::PageDown => self.at = (self.at + page).min(last),
            KeyCode::Home | KeyCode::Char('g') => self.at = 0,
            KeyCode::End | KeyCode::Char('G') => self.at = last,
            // The next file with something that nobody has examined.
            KeyCode::Char('n') => {
                let open = |n: &Node| {
                    matches!(n.file, Ok(file) if self.coverage.files[file].uncounted.is_none()) && n.tally.open > 0
                };
                let mut later = (self.at + 1..=last).chain(0..self.at.min(last));
                if let Some(at) = later.find(|at| open(&self.nodes[*at])) {
                    self.at = at;
                }
            }
            KeyCode::Char('y') => return Do::Copy(self.coverage.report()),
            KeyCode::Enter | KeyCode::Char(' ') | KeyCode::Right | KeyCode::Char('l') => {
                match self.nodes.get(self.at) {
                    Some(Node { file: Ok(file), .. }) => {
                        let file = *file;
                        self.trail.clear();
                        self.enter(file, 0);
                    }
                    Some(Node { file: Err(path), .. }) => {
                        let path = path.clone();
                        if !self.closed.remove(&path) {
                            self.closed.insert(path);
                        }
                        self.plant();
                    }
                    None => {}
                }
            }
            _ => {}
        }
        Do::Nothing
    }

    fn on_code_key(&mut self, key: KeyEvent) -> Do {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        if let Some(found) = &mut self.found {
            let last = found.hits.len().saturating_sub(1);
            match key.code {
                KeyCode::Up | KeyCode::Char('k') => found.at = found.at.saturating_sub(1),
                KeyCode::Down | KeyCode::Char('j') => found.at = (found.at + 1).min(last),
                KeyCode::Enter => {
                    if let Some(hit) = found.hits.get(found.at) {
                        let (file, line) = (hit.file, hit.line);
                        self.go(file, line);
                    }
                }
                KeyCode::Char('c') => return self.ask_callers(),
                KeyCode::Esc | KeyCode::Char('q') => self.found = None,
                _ => {}
            }
            return Do::Nothing;
        }
        let page = (self.body.height as usize).max(3) - 2;
        let name = self.name();
        let Some(code) = &mut self.code else { return Do::Nothing };
        let last = self.coverage.files[code.file].lines.len().saturating_sub(1);
        let before = code.line;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if code.from.is_some() => code.from = None,
            KeyCode::Esc | KeyCode::Char('q') => self.code = None,
            KeyCode::Up if shift => self.stretch(before.saturating_sub(1)),
            KeyCode::Char('K') => self.stretch(before.saturating_sub(1)),
            KeyCode::Down if shift => self.stretch((before + 1).min(last)),
            KeyCode::Char('J') => self.stretch((before + 1).min(last)),
            KeyCode::Up | KeyCode::Char('k') => self.step(before.saturating_sub(1)),
            KeyCode::Down | KeyCode::Char('j') => self.step((before + 1).min(last)),
            KeyCode::PageUp => self.step(before.saturating_sub(page)),
            KeyCode::PageDown => self.step((before + page).min(last)),
            KeyCode::Home | KeyCode::Char('g') => self.step(0),
            KeyCode::End | KeyCode::Char('G') => self.step(last),
            KeyCode::Left | KeyCode::Char('h') => self.choose(-1),
            KeyCode::Right | KeyCode::Char('l') => self.choose(1),
            KeyCode::Char('[') => self.note_top = self.note_top.saturating_sub(WHEEL as usize),
            KeyCode::Char(']') => self.note_top += WHEEL as usize,
            KeyCode::Char('s') => self.select(),
            KeyCode::Char('m') => self.mark(),
            KeyCode::Char('n') => {
                let file = &self.coverage.files[code.file];
                let unread = |at: &usize| !file.yours[*at] && !file.lines[*at].trim().is_empty();
                match (before + 1..=last).chain(0..=before).find(|at| file.lines.len() > *at && unread(at)) {
                    Some(at) => self.step(at),
                    None => self.message = Some("you have read all of this file".into()),
                }
            }
            KeyCode::Char('c') => match name {
                Some((_, name)) => self.found = Some(self.search(&name)),
                None => self.message = Some("there is no name on this line".into()),
            },
            KeyCode::Char('d') => {
                let Some((_, name)) = name else { return Do::Nothing };
                let mut found = self.search(&name);
                found.hits.retain(|hit| hit.defines);
                match &found.hits[..] {
                    [] => self.message = Some(format!("no definition of {name} found")),
                    [hit] => {
                        let (file, line) = (hit.file, hit.line);
                        self.go(file, line);
                    }
                    _ => self.found = Some(found),
                }
            }
            KeyCode::Char(c @ ('a' | 'b')) => {
                if let Some(region) = self.region() {
                    let asks = if c == 'b' { Asks::Break } else { Asks::Anything };
                    self.prompt = Some(Prompt { asks, region, input: Input::default() });
                }
            }
            KeyCode::Char('o') => {
                if let Some(region) = self.region() {
                    let path = self.coverage.root().join(&region.path);
                    return Do::Open(Cite { label: region.label(), path, line: Some(before + 1) });
                }
            }
            KeyCode::Backspace => match self.trail.pop() {
                Some((file, line)) => self.enter(file, line),
                None => self.message = Some("this is where you started".into()),
            },
            _ => {}
        }
        Do::Nothing
    }

    fn step(&mut self, line: usize) {
        if let Some(code) = &mut self.code {
            (code.line, code.from, code.word) = (line, None, None);
            self.note_top = 0;
        }
    }

    fn stretch(&mut self, line: usize) {
        if let Some(code) = &mut self.code {
            code.from.get_or_insert(code.line);
            (code.line, code.word) = (line, None);
        }
    }

    fn choose(&mut self, by: isize) {
        let Some((range, _)) = self.name() else { return };
        let Some(code) = &mut self.code else { return };
        let all = names(&clean(&self.coverage.files[code.file].lines[code.line]));
        let at = all.iter().position(|r| *r == range).unwrap_or(0);
        code.word = Some(at.saturating_add_signed(by).min(all.len() - 1));
    }

    /// Selects the definition here, then the one around it, or a paragraph where there is none.
    fn select(&mut self) {
        let Some(code) = &mut self.code else { return };
        let lines = &self.coverage.files[code.file].lines;
        if lines.is_empty() {
            return;
        }
        let other = code.from.unwrap_or(code.line);
        let (first, last) = (code.line.min(other), code.line.max(other));
        // The line that defines something, below any comments that are already selected.
        let start = (first..=last).find(|at| defines(&lines[*at]).is_some());
        let mut wider = start.or_else(|| around(lines, first)).map(|at| block(lines, at));
        while let Some((a, b)) = wider
            && a >= first
            && b <= last
        {
            wider = around(lines, start.unwrap_or(first).min(a.max(first))).map(|at| block(lines, at));
            if wider.is_some_and(|(c, _)| c >= a) {
                break;
            }
        }
        let (a, b) = wider.filter(|(a, b)| *a <= first && *b >= last).unwrap_or_else(|| paragraph(lines, code.line));
        (code.from, code.line, code.word) = (Some(b), a, None);
    }

    fn mark(&mut self) {
        let Some(region) = self.region() else { return };
        let Some(code) = &mut self.code else { return };
        let first = region.from - 1;
        let after = first + region.lines.len();
        let file = &mut self.coverage.files[code.file];
        let read = !file.yours[first..after].iter().all(|y| *y);
        file.yours[first..after].fill(read);
        if read {
            code.line = after.min(file.lines.len() - 1);
        }
        (code.from, code.word) = (None, None);
        self.keep(&Entry::Mark { region, read });
        self.plant();
    }

    pub fn on_mouse(&mut self, mouse: MouseEvent) -> Do {
        let at = Position::new(mouse.column, mouse.row);
        let row = mouse.row.saturating_sub(self.body.y) as usize;
        let wheel = match mouse.kind {
            MouseEventKind::ScrollUp => -WHEEL,
            MouseEventKind::ScrollDown => WHEEL,
            _ => 0,
        };
        if wheel != 0 {
            if self.margin.contains(at) {
                self.note_top = self.note_top.saturating_add_signed(wheel);
            } else if let Some(code) = &self.code {
                let last = self.coverage.files[code.file].lines.len().saturating_sub(1);
                self.step(code.line.saturating_add_signed(wheel).min(last));
            } else {
                self.at = self.at.saturating_add_signed(wheel).min(self.nodes.len().saturating_sub(1));
            }
            return Do::Nothing;
        }
        if mouse.kind == MouseEventKind::Down(MouseButton::Left) && self.margin.contains(at) {
            let spot = self.spots.get((mouse.row - self.margin.y) as usize).cloned().flatten();
            match spot {
                Some(Spot::Hit(hit)) => {
                    if let Some(hit) = self.found.as_ref().and_then(|f| f.hits.get(hit)) {
                        let (file, line) = (hit.file, hit.line);
                        self.go(file, line);
                    }
                }
                Some(Spot::Row(row)) => {
                    if let Some(cite) = row.cite((mouse.column - self.margin.x) as usize) {
                        self.show(&cite.clone());
                    }
                }
                None => {}
            }
            return Do::Nothing;
        }
        if !self.body.contains(at) {
            return Do::Nothing;
        }
        if self.code.is_none() {
            if mouse.kind == MouseEventKind::Down(MouseButton::Left) && self.top + row < self.nodes.len() {
                let again = self.at == self.top + row;
                self.at = self.top + row;
                if again {
                    return self.on_tree_key(KeyCode::Enter.into());
                }
            }
            return Do::Nothing;
        }
        let Some(line) = self.code_rows.get(row).copied() else { return Do::Nothing };
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => self.step(line),
            MouseEventKind::Drag(MouseButton::Left) => self.stretch(line),
            _ => {}
        }
        Do::Nothing
    }

    pub fn draw(&mut self, frame: &mut Frame, area: Rect, width: u16) {
        let asks = self.prompt.as_ref().map(|p| match p.asks {
            Asks::Break => "which assumption? enter alone lets the model choose",
            Asks::Anything => "what do you want to know?",
        });
        let (input, cursor) = self
            .prompt
            .as_ref()
            .map_or_else(Default::default, |p| p.input.layout(width.saturating_sub(2).max(1) as usize));
        let rows = input.len().min(super::MAX_INPUT_ROWS) as u16;
        let [body, rule, input_area] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1), Constraint::Length(rows)]).areas(area);
        let title = if self.code.is_some() { self.draw_code(frame, body) } else { self.draw_tree(frame, body) };
        let title = asks.map_or(title, |asks| {
            format!("{} · {asks}", self.prompt.as_ref().map_or_else(String::new, |p| p.region.label()))
        });
        let color = teal();
        frame.render_widget(Line::styled(format!("── {} {}", clean(&title), "─".repeat(width as usize)), color), rule);
        if self.prompt.is_some() {
            let first = (cursor.1 + 1).saturating_sub(rows as usize);
            for (i, (text, area)) in input[first..].iter().zip(input_area.rows()).enumerate() {
                let mark = if first + i == 0 { "› " } else { "  " };
                frame.render_widget(Line::from(vec![Span::styled(mark, color), Span::raw(text.clone())]), area);
            }
            let x = (input_area.x + 2 + cursor.0 as u16).min(area.right().saturating_sub(1));
            frame.set_cursor_position(Position::new(x, input_area.y + (cursor.1 - first) as u16));
        }
    }

    pub fn status(&self) -> String {
        if let Some(message) = &self.message {
            return message.clone();
        }
        if self.prompt.is_some() {
            return "enter asks · esc cancels".into();
        }
        match (&self.code, &self.found) {
            (None, _) => "enter opens · n next unexamined · y copies the report · esc to the conversation".into(),
            (_, Some(_)) => "↑↓ choose · enter goes there · c asks the model who really calls it · esc closes".into(),
            _ => "m read · s block · c callers · d definition · b break · a ask · backspace back · ? all keys · esc files"
                .into(),
        }
    }

    fn draw_tree(&mut self, frame: &mut Frame, area: Rect) -> String {
        let [head, area] = Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(area);
        self.body = area;
        self.margin = Rect::default();
        let (width, height) = (area.width as usize, area.height as usize);
        // Names, lines, and twice a bar with its share.
        let room = width.saturating_sub(2 + 7 + 2 * 7 + 1);
        let bars = (room / 3).min(40);
        let name = room.saturating_sub(2 * bars);
        let heads = format!("  {}{:>7}  {}  {}", fill("", name), "lines", fill("the model", bars + 5), "you");
        frame.render_widget(Line::styled(heads, dim()), head);
        if height == 0 {
            return String::new();
        }
        self.top = self.top.min(self.at).max((self.at + 1).saturating_sub(height));
        for (i, (node, row)) in self.nodes.iter().skip(self.top).zip(area.rows()).enumerate() {
            let chosen = self.top + i == self.at;
            let t = node.tally;
            let file = node.file.as_ref().ok().map(|f| &self.coverage.files[*f]);
            let title = format!("{}{}", "  ".repeat(node.depth), node.name);
            let look = if chosen { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() };
            let mut spans = vec![Span::styled(if chosen { "› " } else { "  " }, teal())];
            if let Some(why) = file.and_then(|f| f.uncounted) {
                spans.push(Span::styled(fill(&title, name), dim()));
                spans.push(Span::styled(format!("{:>7}  {why}", t.lines), dim()));
            } else {
                let closed = matches!(&node.file, Err(path) if self.closed.contains(path));
                let (model, you) = match file {
                    Some(file) => {
                        let yours: Vec<Shown> =
                            file.yours.iter().map(|y| if *y { Shown::Read } else { Shown::No }).collect();
                        (bar(&file.shown, bars), bar(&yours, bars))
                    }
                    None => (
                        shares(&[(t.read, Shown::Read), (t.output, Shown::Output), (t.hit, Shown::Hit)], t.lines, bars),
                        shares(&[(t.yours, Shown::Read)], t.lines, bars),
                    ),
                };
                spans.extend([
                    Span::styled(fill(&(title + if closed { " …" } else { "" }), name), look),
                    Span::styled(format!("{:>7}  ", t.lines), dim()),
                    Span::styled(fill(&model, bars), dim()),
                    Span::styled(format!("{:>5}  ", percent(t.read + t.output, t.lines)), dim()),
                    Span::styled(fill(&you, bars), teal()),
                    Span::styled(format!("{:>5}", percent(t.yours, t.lines)), dim()),
                ]);
            }
            let line = Line::from(spans);
            frame.render_widget(if chosen { line.style(ground()) } else { line }, row);
        }
        let t = self.coverage.total();
        format!(
            "{} lines · read: model {}, you {} · not examined {} · █ read ▒ command output ░ hits or little",
            t.lines,
            percent(t.read, t.lines),
            percent(t.yours, t.lines),
            percent(t.open, t.lines)
        )
    }

    fn draw_code(&mut self, frame: &mut Frame, area: Rect) -> String {
        let Some(code) = &self.code else { return String::new() };
        let file = &self.coverage.files[code.file];
        let noted = self.notes.iter().any(|n| n.region.path == file.path);
        let busy = noted || !self.pending.is_empty() || self.found.is_some() || self.help;
        let (body, margin) = if frame.area().width >= WIDE {
            let [body, _, margin] =
                Layout::horizontal([Constraint::Min(0), Constraint::Length(2), Constraint::Percentage(36)]).areas(area);
            (body, margin)
        } else if busy {
            let [body, line, margin] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1), Constraint::Percentage(40)]).areas(area);
            frame.render_widget(Line::styled("─".repeat(line.width as usize), dim()), line);
            (body, margin)
        } else {
            (area, Rect::default())
        };
        (self.body, self.margin) = (body, margin);

        let digits = file.lines.len().to_string().len().max(3);
        // The cursor, the number, what the model saw, what the analyst read.
        let gutter = 2 + digits + 4;
        let room = (body.width as usize).saturating_sub(gutter).max(1);
        let rows_of = |at: usize| wrap(&clean(&file.lines[at]), room);
        let height = body.height as usize;
        let other = code.from.unwrap_or(code.line);
        let chosen = code.line.min(other)..=code.line.max(other);
        // Keeps some lines around the cursor in view, and all of the selection if it fits: nobody should mark what they
        // have not seen.
        let near = height / 4;
        let mut top = code.top.min(chosen.start().saturating_sub(near.min(3))).min(code.line.saturating_sub(near));
        if code.top <= code.line.saturating_sub(near) && code.top <= *chosen.start() {
            top = code.top;
        }
        let until = (code.line + near).max(*chosen.end()).min(file.lines.len().saturating_sub(1));
        let mut used: usize = if file.lines.is_empty() { 0 } else { (top..=until).map(|at| rows_of(at).len()).sum() };
        while used > height && top < code.line {
            used -= rows_of(top).len();
            top += 1;
        }
        let word = self.name().map(|(range, _)| range);
        let mut screen = body.rows();
        let mut shown = Vec::new();
        'lines: for at in top..file.lines.len() {
            for (i, part) in rows_of(at).into_iter().enumerate() {
                let Some(area) = screen.next() else { break 'lines };
                let here = at == code.line;
                let mark = if here && i == 0 {
                    "› "
                } else if code.from.is_some() && chosen.contains(&at) {
                    "│ "
                } else {
                    "  "
                };
                let number = if i == 0 { format!("{:>digits$} ", at + 1) } else { " ".repeat(digits + 1) };
                let model = match file.shown[at] {
                    Shown::No => ' ',
                    Shown::Read => '▌',
                    other => glyph(other),
                };
                let mut spans = vec![
                    Span::styled(mark, teal()),
                    Span::styled(number, if here { teal() } else { dim() }),
                    Span::styled(model.to_string(), dim()),
                    Span::styled(if file.yours[at] { "▌ " } else { "  " }, teal()),
                ];
                let text = clean(&file.lines[at]);
                match word.as_ref().filter(|_| here).map(|w| w.start.max(part.start)..w.end.min(part.end)) {
                    Some(w) if w.start < w.end => spans.extend([
                        Span::raw(text[part.start..w.start].to_owned()),
                        Span::styled(
                            text[w.clone()].to_owned(),
                            teal().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                        ),
                        Span::raw(text[w.end..part.end].to_owned()),
                    ]),
                    _ => spans.push(Span::raw(text[part].to_owned())),
                }
                let line = Line::from(spans);
                frame.render_widget(if chosen.contains(&at) { line.style(ground()) } else { line }, area);
                shown.push(at);
            }
        }
        let tally = file.tally();
        let mut title: Vec<String> = self
            .trail
            .iter()
            .rev()
            .take(3)
            .rev()
            .map(|(file, line)| {
                format!("{}:{} › ", self.coverage.files[*file].path.rsplit('/').next().unwrap_or(""), line + 1)
            })
            .collect();
        title.push(format!(
            "{}:{} · {} lines · model {}, you {}",
            file.path,
            code.line + 1,
            tally.lines,
            percent(tally.read + tally.output, tally.lines),
            percent(tally.yours, tally.lines)
        ));
        self.code_rows = shown;
        if let Some(code) = &mut self.code {
            code.top = top;
        }
        self.draw_margin(frame, margin);
        title.concat()
    }

    fn draw_margin(&mut self, frame: &mut Frame, area: Rect) {
        let (width, height) = (area.width as usize, area.height as usize);
        self.spots = vec![None; height];
        if width == 0 || height == 0 {
            return;
        }
        let quiet = |text: &str| text::plain(text, Span::raw("  "), dim(), width);
        // The rows to show, and the block that must be seen: blocks stand beside their lines where there is room.
        let mut blocks: Vec<(usize, Vec<Beside>)> = Vec::new();
        let mut main = None;
        let plain = |rows: Vec<text::Row>| -> Vec<Beside> {
            rows.into_iter().map(|row| (row.clone(), Some(Spot::Row(Box::new(row))))).collect()
        };
        if self.help {
            let mut rows = Vec::new();
            HELP.lines().for_each(|l| rows.extend(quiet(l)));
            blocks.push((0, plain(rows)));
            main = Some(0);
        } else if let Some(found) = &self.found {
            let count = found.hits.len();
            let more = if found.more { "+" } else { "" };
            let mut rows = plain(text::plain(
                &format!("{} · {count}{more} places have this name", found.name),
                Span::styled("▸ ", teal()),
                teal(),
                width,
            ));
            // Two rows each, and the chosen one in view.
            let fits = (height.saturating_sub(4) / 2).max(1);
            let first = (found.at + 1).saturating_sub(fits);
            for (i, hit) in found.hits.iter().enumerate().skip(first).take(fits) {
                let inside = hit.inside.as_ref().map_or_else(String::new, |name| format!(" in {name}"));
                let what = if hit.defines { " defines it" } else { "" };
                let mark = if i == found.at { "› " } else { "  " };
                let place = cut(&format!("{}{inside}{what}", self.label(hit)), width.saturating_sub(2));
                let code = cut(self.coverage.files[hit.file].lines[hit.line].trim(), width.saturating_sub(4));
                let look = if i == found.at { Style::new().add_modifier(Modifier::BOLD) } else { Style::new() };
                let pair = text::plain(&place, Span::styled(mark, teal()), look, width).into_iter();
                let pair = pair.chain(text::plain(&format!("  {code}"), Span::raw("  "), dim(), width));
                rows.extend(pair.map(|row| (row, Some(Spot::Hit(i)))));
            }
            if found.uncounted > 0 {
                rows.extend(plain(quiet(&format!("and {} in files that are not counted", found.uncounted))));
            }
            blocks.push((0, rows));
            main = Some(0);
        } else if let Some(code) = &self.code {
            let file = &self.coverage.files[code.file];
            let row_of = |line: usize| match self.code_rows.iter().position(|at| *at >= line) {
                Some(row) if self.code_rows.first().is_some_and(|top| *top <= line) => Some(row),
                _ => None,
            };
            let root = self.coverage.root();
            // Of the notes at the cursor, the newest is open.
            let place = |region: &Region| file.locate(region).map_or((region.from - 1, true), |at| (at, false));
            let at_cursor = |region: &Region| {
                let (at, _) = place(region);
                region.path == file.path && (at..at + region.lines.len()).contains(&code.line)
            };
            let open = self.notes.iter().rposition(|n| at_cursor(&n.region));
            // Those that are asked come after the notes, by number.
            let mut mine: Vec<(usize, usize)> = self
                .notes
                .iter()
                .enumerate()
                .filter(|(_, n)| n.region.path == file.path)
                .map(|(i, n)| (place(&n.region).0, i))
                .collect();
            let asked = self.pending.iter().rposition(|p| at_cursor(&p.region)).map(|i| self.notes.len() + i);
            let open = asked.or(open);
            for (i, pending) in self.pending.iter().enumerate().filter(|(_, p)| p.region.path == file.path) {
                mine.push((place(&pending.region).0, self.notes.len() + i));
            }
            mine.sort_unstable();
            for (line, which) in mine {
                let current = open == Some(which);
                let Some(anchor) = row_of(line).or(current.then_some(0)) else { continue };
                let mut rows = Vec::new();
                match self.notes.get(which) {
                    None => {
                        let pending = &self.pending[which - self.notes.len()];
                        let head = format!("{} · {}", pending.region.label(), pending.question);
                        rows.extend(text::plain(&head, Span::styled("▸ ", teal()), teal(), width));
                        if pending.answer.trim().is_empty() {
                            let doing = pending.call.as_ref().map_or_else(|| "thinking".into(), Call::summary);
                            rows.extend(quiet(&cut(&doing, (width.saturating_sub(2)) * 2)));
                        } else {
                            rows.extend(text::markdown(&pending.answer, width));
                        }
                    }
                    Some(note) if current => {
                        let head = format!("{} · {}", note.region.label(), note.question);
                        rows.extend(text::plain(&head, Span::styled("▸ ", teal()), teal(), width));
                        if place(&note.region).1 {
                            rows.extend(text::plain("the code has changed since", Span::raw("  "), magenta(), width));
                        }
                        rows.extend(text::markdown(&note.answer, width));
                    }
                    Some(note) => {
                        let line = cut(&format!("{}: {}", note.question, note.answer), width.saturating_sub(2));
                        rows.extend(text::plain(&line, Span::styled("▸ ", dim()), dim(), width));
                    }
                }
                text::link(&mut rows, root, true);
                if current {
                    main = Some(blocks.len());
                }
                blocks.push((anchor, plain(rows)));
            }
            if blocks.is_empty() {
                blocks.push((0, plain(quiet("? shows all keys"))));
            }
        }

        let Some(main) = main else {
            let mut y = 0;
            for (anchor, rows) in blocks {
                y = y.max(anchor);
                y = self.put(frame, area, y, rows);
            }
            return;
        };
        // The open block gets the room it needs, and the others what is left above and below.
        let (anchor, rows) = &blocks[main];
        let end = rows.len().saturating_sub(height);
        self.note_top = self.note_top.min(end);
        let start = (*anchor).min(height.saturating_sub(rows.len()));
        let mut y = 0;
        for (anchor, rows) in &blocks[..main] {
            y = y.max(*anchor);
            if y + rows.len() > start {
                break;
            }
            y = self.put(frame, area, y, rows.clone());
        }
        let open = rows[self.note_top..].to_vec();
        let mut y = self.put(frame, area, start, open);
        for (anchor, rows) in &blocks[main + 1..] {
            y = self.put(frame, area, y.max(*anchor), rows.clone());
        }
        if self.note_top < end {
            let more = Line::styled(cut("  ] scrolls to the rest", width), teal());
            let last = Rect { y: area.bottom() - 1, height: 1, ..area };
            frame.render_widget(ratatui::widgets::Clear, last);
            frame.render_widget(more, last);
        }
    }

    fn put(&mut self, frame: &mut Frame, area: Rect, from: usize, rows: Vec<Beside>) -> usize {
        let mut y = from;
        for (row, spot) in rows {
            if y >= area.height as usize {
                break;
            }
            frame.render_widget(row.line, Rect { y: area.y + y as u16, height: 1, ..area });
            self.spots[y] = spot;
            y += 1;
        }
        y
    }
}

/// Breaks a line of code at the width, as parts of the text. Nothing may be out of view.
fn wrap(line: &str, width: usize) -> Vec<Range<usize>> {
    let (mut parts, mut start, mut used) = (Vec::new(), 0, 0);
    for (i, c) in line.char_indices() {
        let w = c.width().unwrap_or(0);
        if used + w > width && i > start {
            parts.push(start..i);
            (start, used) = (i, 0);
        }
        used += w;
    }
    parts.push(start..line.len());
    parts
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn lines(text: &str) -> Vec<String> {
        text.lines().map(str::to_owned).collect()
    }

    const A: &str = "\
use b;

/// adds
#[inline]
pub fn add(
    x: u8,
) -> u8 {
    if x > 1 {
        helper(x);
    }
    x
}

fn helper(x: u8) {}
";

    fn reader() -> (tempfile::TempDir, Reader) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("code/src")).unwrap();
        std::fs::write(root.join("code/src/a.rs"), A).unwrap();
        std::fs::write(root.join("code/b.rs"), "fn main() {\n    helper(2);\n}\n").unwrap();
        let reader = Reader::new(&root.join("code"), &root, "acme").unwrap();
        (tmp, reader)
    }

    fn press(reader: &mut Reader, keys: &str) -> Do {
        let mut last = Do::Nothing;
        for c in keys.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                '<' => KeyCode::Backspace,
                '^' => KeyCode::Esc,
                c => KeyCode::Char(c),
            };
            last = reader.on_key(code.into());
        }
        last
    }

    fn screen(reader: &mut Reader, width: u16, height: u16) -> String {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| reader.draw(f, f.area(), width)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = buffer.content().chunks(width as usize);
        rows.map(|r| r.iter().map(|c| c.symbol()).collect::<String>().trim_end().to_owned() + "\n").collect()
    }

    /// Opens src/a.rs, the last file, at a line.
    fn open(reader: &mut Reader, line: usize) {
        press(reader, "G\n");
        press(reader, &"j".repeat(line - 1));
    }

    #[test]
    fn finds_what_a_line_defines() {
        for (line, name) in [
            ("pub(crate) async fn go<T>(x: T) {", "go"),
            ("    def run(self):", "run"),
            ("func (s *Server) Serve() error {", "Serve"),
            ("export default class App {", "App"),
            ("static int parse(char *s)", "parse"),
        ] {
            assert_eq!(defines(line), Some(name), "{line}");
        }
        for line in ["    go(x);", "return go(x);", "x = go(1)", "    if go(x) {"] {
            assert_eq!(defines(line), None, "{line}");
        }
    }

    #[test]
    fn a_block_has_its_comments_and_its_end() {
        let a = lines(A);
        assert_eq!(block(&a, 4), (2, 11));
        assert_eq!((around(&a, 8), around(&a, 0)), (Some(4), None));
        let py = lines("import os\n\ndef one():\n    x\n\n    y\n\ndef two():\n    z\n");
        assert_eq!((block(&py, 2), block(&py, 7)), ((2, 5), (7, 8)));
    }

    #[test]
    fn a_bar_shows_the_middle_and_never_hides_a_little() {
        use Shown::{Hit, No, Output, Read};
        assert_eq!(bar(&[Read, Read, Output, Output, No, No, No, Hit], 4), "█▒·░");
        // One line that was read does not make its part look read.
        assert_eq!(bar(&[Read, No, No, No], 1), "░");
        assert_eq!((bar(&[Read], 9), bar(&[], 9)), ("█".into(), String::new()));
        assert_eq!(shares(&[(1, Read), (50, Output)], 100, 10), "█▒▒▒▒▒····");
    }

    #[test]
    fn marking_moves_on_and_is_kept() {
        let (tmp, mut r) = reader();
        open(&mut r, 9);
        press(&mut r, "sm");
        assert_eq!(r.code.as_ref().unwrap().line, 12);
        assert_eq!(r.coverage.total().yours, 10);
        let s = screen(&mut r, 60, 20);
        assert!(s.contains("  3  ▌ /// adds") && s.contains("  1    use b;") && s.contains("you 71%"), "{s}");
        // Again on lines that are all marked takes it back.
        press(&mut r, "kkm");
        assert_eq!(r.coverage.total().yours, 9);
        let root = tmp.path().canonicalize().unwrap();
        let mut again = Reader::new(&root.join("code"), &root, "acme").unwrap();
        assert_eq!(again.coverage.total().yours, 9);
        let s = screen(&mut again, 90, 12);
        assert!(s.contains("src/") && s.contains("a.rs") && s.contains("not examined 47%"), "{s}");
    }

    #[test]
    fn a_selected_block_is_in_view_if_it_fits() {
        let (tmp, _) = reader();
        let code = format!("{}fn last() {{\n{}}}\n{}", "x\n".repeat(50), "    y;\n".repeat(10), "z\n".repeat(50));
        std::fs::write(tmp.path().join("code/src/a.rs"), code).unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut r = Reader::new(&root.join("code"), &root, "acme").unwrap();
        open(&mut r, 51);
        let s = screen(&mut r, 60, 21);
        assert!(s.contains(" 51 ") && s.contains(" 56 "), "{s}");
        press(&mut r, "s");
        let s = screen(&mut r, 60, 21);
        assert!(s.contains("›  51 ") && s.contains("│  62 "), "{s}");
        // Going back up keeps some lines above the cursor.
        press(&mut r, &"k".repeat(20));
        let s = screen(&mut r, 60, 21);
        assert!(s.contains("›  31 ") && s.contains(" 27 "), "{s}");
    }

    #[test]
    fn finds_callers_and_the_way_back() {
        let (_tmp, mut r) = reader();
        open(&mut r, 14);
        press(&mut r, "c");
        let s = screen(&mut r, 160, 20);
        assert!(s.contains("helper · 3 places") && s.contains("src/a.rs:14 defines it"), "{s}");
        assert!(s.contains("b.rs:2 in main") && s.contains("src/a.rs:9 in add"), "{s}");
        press(&mut r, "j\n");
        assert!(screen(&mut r, 160, 20).contains("a.rs:14 › b.rs:2"));
        press(&mut r, "d");
        assert_eq!(r.code.as_ref().unwrap().line, 13);
        press(&mut r, "<<");
        assert_eq!((r.code.as_ref().unwrap().line, r.trail.len()), (13, 0));
        press(&mut r, "c");
        let Do::Ask { prompt, .. } = press(&mut r, "c") else { panic!() };
        assert!(
            prompt.contains("I am reading src/a.rs:14. Who calls `helper`?") && prompt.contains("- b.rs:2 in main")
        );
    }

    #[test]
    fn an_answer_becomes_a_note_beside_its_lines() {
        let (tmp, mut r) = reader();
        open(&mut r, 9);
        press(&mut r, "b");
        assert!(screen(&mut r, 160, 20).contains("which assumption?"));
        let Do::Ask { id, prompt } = press(&mut r, "x is small\n") else { panic!() };
        let aside = |event| Event::Aside { id, event: Box::new(event) };
        assert!(prompt.contains("src/a.rs:9.") && prompt.contains("break this assumption: x is small"), "{prompt}");
        let call = Call { id: String::new(), name: "read".into(), args: json!({"path": "b.rs"}) };
        r.on_event(&aside(Event::Text("let me look".into())));
        r.on_event(&aside(Event::ToolStart(call)));
        assert!(screen(&mut r, 160, 20).contains("read path=b.rs"));
        r.on_event(&aside(Event::ToolEnd { output: "1\tfn main() {\n".into(), failed: false }));
        assert_eq!(r.coverage.total().read, 1);
        // What the conversation says and does is not the answer.
        r.on_event(&Event::Text("all is well".into()));
        r.on_event(&Event::Done);
        assert_eq!((r.pending.len(), r.pending[0].answer.as_str()), (1, ""));
        r.on_event(&aside(Event::Text("It **broke**, see b.rs:2.".into())));
        r.on_event(&aside(Event::Done));
        let s = screen(&mut r, 160, 20);
        let row = s.lines().find(|l| l.contains("break: x is small")).unwrap();
        assert!(row.contains("helper(x);") && s.contains("It broke, see b.rs:2.") && !s.contains("let me look"), "{s}");
        // Away from its lines a note is one row, and a narrow screen has it below.
        press(&mut r, "gg");
        assert!(screen(&mut r, 160, 20).contains("▸ break: x is small: It **broke**"));
        assert!(screen(&mut r, 80, 30).contains("▸ break: x is small"));

        std::fs::write(tmp.path().join("code/src/a.rs"), "changed\n".repeat(20)).unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut r = Reader::new(&root.join("code"), &root, "acme").unwrap();
        open(&mut r, 9);
        assert!(screen(&mut r, 160, 20).contains("the code has changed since"));
    }

    #[test]
    fn several_questions_are_open_at_once() {
        let (_tmp, mut r) = reader();
        open(&mut r, 1);
        let Do::Ask { id: first, .. } = press(&mut r, "awhy?\n") else { panic!() };
        press(&mut r, "G");
        let Do::Ask { id: second, .. } = press(&mut r, "ahow?\n") else { panic!() };
        let s = screen(&mut r, 160, 20);
        assert!(s.contains("why?") && s.contains("how?"), "{s}");
        // ctrl-c ends the last one, and half an answer is not noted.
        let aside = |id, event| Event::Aside { id, event: Box::new(event) };
        r.on_event(&aside(second, Event::Text("By".into())));
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(r.on_key(ctrl_c), Do::Stop(second));
        r.on_event(&aside(second, Event::Done));
        r.on_event(&aside(first, Event::Text("Because".into())));
        r.on_event(&aside(first, Event::Done));
        assert_eq!(r.notes.iter().map(|n| n.answer.as_str()).collect::<Vec<_>>(), ["Because"]);
        assert_eq!(r.on_key(ctrl_c), Do::Nothing);
    }

    #[test]
    fn long_lines_are_wrapped_and_nothing_is_too_small_to_draw() {
        assert_eq!(wrap("abcdef", 4), [0..4, 4..6]);
        assert_eq!(wrap("", 4).len(), 1);
        let (_tmp, mut r) = reader();
        for (width, height) in [(1, 1), (5, 3), (20, 4), (150, 2), (150, 40)] {
            screen(&mut r, width, height);
        }
        open(&mut r, 5);
        press(&mut r, "?");
        for (width, height) in [(1, 1), (5, 3), (20, 4), (150, 2), (150, 40)] {
            screen(&mut r, width, height);
        }
        press(&mut r, "?ca");
        for (width, height) in [(1, 1), (5, 3), (20, 4), (150, 2), (150, 40)] {
            screen(&mut r, width, height);
        }
    }
}
