//! Turns text into rows of the transcript. A row knows which part of it is only layout, so that copying gives the text
//! as it was before it was wrapped and indented.

use std::ops::Range;
use std::path::Path;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::cite::{self, Cite};
use crate::theme::{dim, teal};

type Cell = (char, Style);

/// A row, counted from the start of the transcript, and a column.
pub type Place = (usize, usize);

#[derive(Debug, Clone, Default)]
pub struct Row {
    pub line: Line<'static>,
    /// Columns at the start that are layout.
    margin: usize,
    /// Set if this row goes on from the one before: the spaces that were dropped between them.
    joint: Option<String>,
    /// The columns that name a file.
    cites: Vec<(Range<usize>, Cite)>,
}

impl Row {
    fn new(margin: Vec<Span<'static>>, cells: &[Cell], joint: Option<String>) -> Self {
        let width = margin.iter().map(|s| s.content.width()).sum();
        let mut spans = margin;
        spans.extend(spans_of(cells));
        Self { line: Line::from(spans), margin: width, joint, cites: Vec::new() }
    }

    /// The characters, their styles, and whether they are text in these columns.
    fn within(&self, columns: Range<usize>) -> impl Iterator<Item = (Cell, bool)> {
        let mut next = 0;
        let cells = self.line.spans.iter().flat_map(|s| s.content.chars().map(|c| (c, s.style)));
        cells.map(move |cell| {
            let width = cell.0.width().unwrap_or(0);
            // A combining character belongs to the column before it.
            let column = if width == 0 { usize::saturating_sub(next, 1) } else { next };
            next += width;
            (cell, column >= self.margin && columns.contains(&column))
        })
    }

    /// Puts a background behind the whole row, up to the edge of the screen.
    pub fn shade(&mut self, ground: Style) {
        self.line.style = ground;
    }

    /// The row with other styles. Its first span stays a span of its own, because a mark can take its place.
    fn restyled(&self, columns: Range<usize>, style: impl Fn(Style) -> Style) -> Line<'static> {
        let cells = self.within(columns).map(|((c, old), on)| (c, if on { style(old) } else { old }));
        let cells: Vec<Cell> = cells.collect();
        let (first, rest) = cells.split_at(self.line.spans.first().map_or(0, |s| s.content.chars().count()));
        let mut spans = spans_of(first);
        spans.extend(spans_of(rest));
        Line::from(spans).style(self.line.style)
    }

    /// Styles the first columns of the text.
    pub fn paint(&mut self, columns: usize, style: Style) {
        self.line = self.restyled(self.margin..self.margin + columns, |old| old.patch(style));
    }

    pub fn cite(&self, column: usize) -> Option<&Cite> {
        self.cites.iter().find(|(columns, _)| columns.contains(&column)).map(|(_, cite)| cite)
    }

    pub fn highlight(&self, columns: Range<usize>) -> Line<'static> {
        self.restyled(columns, |old| old.add_modifier(Modifier::REVERSED))
    }
}

/// Finds the files that the rows name, also where a name is wrapped. They can be shown quietly, because there are many
/// and the text around them should be read first.
pub fn link(rows: &mut [Row], root: &Path, quiet: bool) {
    for rows in rows.chunk_by_mut(|_, next| next.joint.is_some()) {
        let mut text = String::new();
        // Where in the text each character starts, its row and its columns.
        let mut at = Vec::new();
        for (i, row) in rows.iter().enumerate() {
            text.push_str(row.joint.as_deref().unwrap_or_default());
            let mut column = 0;
            for c in row.line.spans.iter().flat_map(|s| s.content.chars()) {
                let width = c.width().unwrap_or(0);
                if column >= row.margin {
                    at.push((text.len(), i, column..column + width));
                    text.push(c);
                }
                column += width;
            }
        }
        for (range, cite) in cite::places(root, &text) {
            let from = at.partition_point(|(start, ..)| *start < range.start);
            let to = at.partition_point(|(start, ..)| *start < range.end);
            for part in at[from..to].chunk_by(|a, b| a.1 == b.1) {
                let (row, columns) = (&mut rows[part[0].1], part[0].2.start..part[part.len() - 1].2.end);
                if quiet {
                    row.line = row.restyled(columns.clone(), |old| old.patch(dim()));
                }
                row.cites.push((columns, cite.clone()));
            }
        }
    }
}

fn spans_of(cells: &[Cell]) -> Vec<Span<'static>> {
    let runs = cells.chunk_by(|a, b| a.1 == b.1);
    runs.map(|run| Span::styled(run.iter().map(|c| c.0).collect::<String>(), run[0].1)).collect()
}

/// The columns of a row that lie between two places, both included.
pub fn columns(row: usize, from: Place, to: Place) -> Range<usize> {
    let start = if row == from.0 { from.1 } else { 0 };
    let end = if row == to.0 { to.1 + 1 } else { usize::MAX };
    if (from.0..=to.0).contains(&row) { start..end } else { 0..0 }
}

/// The text between two places, without margins and with wrapped lines whole again.
pub fn copy<'a>(rows: impl Iterator<Item = &'a Row>, from: Place, to: Place) -> String {
    let mut out = String::new();
    for (i, row) in rows.enumerate().take(to.0 + 1).skip(from.0) {
        if i > from.0 {
            out.push_str(row.joint.as_deref().unwrap_or("\n"));
        }
        out.extend(row.within(columns(i, from, to)).filter(|(_, on)| *on).map(|((c, _), _)| c));
    }
    out.trim_end().to_owned()
}

/// Makes text from the target or the model safe to show: control characters could drive the terminal, and
/// bidirectional or zero-width ones could make code read differently from what it is.
pub fn clean(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}' => {
                out.push_str(&format!("<U+{:04X}>", c as u32));
            }
            c if c.is_control() => out.push_str(&format!("<U+{:04X}>", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// The text on one line of at most this many columns.
pub fn cut(text: &str, width: usize) -> String {
    let text = clean(&text.replace('\n', " "));
    if text.width() <= width {
        return text;
    }
    let mut used = 1;
    let fits = |c: &char| {
        used += c.width().unwrap_or(0);
        used <= width
    };
    text.chars().take_while(fits).collect::<String>() + "…"
}

fn columns_of(cells: &[Cell]) -> usize {
    cells.iter().map(|(c, _)| c.width().unwrap_or(0)).sum()
}

/// Wraps one line at spaces where it can and inside words where it must. Indentation is kept. Every row after the first
/// comes with the spaces dropped before it.
fn wrap(line: &[Cell], width: usize) -> Vec<(Vec<Cell>, Option<String>)> {
    let mut rows = Vec::new();
    let (mut row, mut used, mut joint) = (Vec::<Cell>::new(), 0, None::<String>);
    // Where the row can break: after a space that follows a word.
    let mut space = None;
    for &(c, style) in line {
        let w = c.width().unwrap_or(0);
        if used + w > width && !row.is_empty() {
            // Before a space the row can end as it is.
            let rest = space.take().filter(|_| c != ' ').map_or_else(Vec::new, |at| row.split_off(at));
            let kept = row.iter().rposition(|(c, _)| *c != ' ').map_or(0, |i| i + 1);
            let dropped = row.split_off(kept).iter().map(|(c, _)| c).collect();
            rows.push((std::mem::replace(&mut row, rest), joint.replace(dropped)));
            used = columns_of(&row);
        }
        if let (' ', true, Some(joint)) = (c, row.is_empty(), &mut joint) {
            joint.push(' ');
            continue;
        }
        row.push((c, style));
        used += w;
        if c == ' ' && row.iter().any(|(c, _)| *c != ' ') {
            space = Some(row.len());
        }
    }
    rows.push((row, joint));
    rows
}

/// Text as it is, with a mark before its first row.
pub fn plain(text: &str, mark: Span<'static>, style: Style, width: usize) -> Vec<Row> {
    let mut rows = Vec::new();
    for line in clean(text).split('\n') {
        let cells: Vec<Cell> = line.chars().map(|c| (c, style)).collect();
        for (cells, joint) in wrap(&cells, width.saturating_sub(2).max(1)) {
            let margin = if rows.is_empty() { mark.clone() } else { Span::raw("  ") };
            rows.push(Row::new(vec![margin], &cells, joint));
        }
    }
    rows
}

pub fn markdown(text: &str, width: usize) -> Vec<Row> {
    let mut page = Page { width, ..Page::default() };
    for event in Parser::new_ext(text, Options::ENABLE_TABLES) {
        page.event(event);
    }
    page.flush();
    page.rows
}

#[derive(Default)]
struct Page {
    width: usize,
    rows: Vec<Row>,
    line: Vec<Cell>,
    heading: bool,
    bold: usize,
    italic: usize,
    quotes: usize,
    code: bool,
    /// The next number of every open list, or None for one with bullets.
    lists: Vec<Option<u64>>,
    /// How far the text of every open list item is indented.
    indents: Vec<usize>,
    /// The bullet or number that goes before the next row.
    marker: Option<String>,
    /// Targets of open links, and where in the line their text starts.
    links: Vec<(String, usize)>,
    table: Vec<Vec<Vec<Cell>>>,
    in_table: bool,
}

impl Page {
    fn event(&mut self, event: Event) {
        match event {
            Event::Start(tag) => self.start(tag),
            Event::End(tag) => self.end(tag),
            Event::Code(text) => self.text(&text, self.style().patch(teal())),
            // Html is shown and not interpreted, since here it is mostly the subject.
            Event::Text(text) | Event::Html(text) | Event::InlineHtml(text) => self.text(&text, self.style()),
            Event::SoftBreak | Event::HardBreak => self.text("\n", Style::new()),
            Event::Rule => {
                self.block();
                self.text(&"─".repeat(self.room()), dim());
                self.flush();
            }
            _ => {}
        }
    }

    fn start(&mut self, tag: Tag) {
        match tag {
            Tag::Paragraph | Tag::HtmlBlock => self.block(),
            Tag::Heading { .. } => {
                self.block();
                self.bold += 1;
                self.heading = true;
            }
            Tag::BlockQuote(_) => {
                self.block();
                self.quotes += 1;
            }
            Tag::CodeBlock(_) => {
                self.block();
                self.code = true;
            }
            Tag::List(first) => {
                self.block();
                self.lists.push(first);
            }
            Tag::Item => {
                let marker = match self.lists.last_mut() {
                    Some(Some(n)) => {
                        *n += 1;
                        format!("{}. ", *n - 1)
                    }
                    _ => "- ".into(),
                };
                self.indents.push(marker.len());
                self.marker = Some(marker);
            }
            Tag::Table(_) => {
                self.block();
                self.in_table = true;
            }
            Tag::TableHead => {
                self.table.push(Vec::new());
                self.bold += 1;
            }
            Tag::TableRow => self.table.push(Vec::new()),
            Tag::Strong => self.bold += 1,
            Tag::Emphasis => self.italic += 1,
            Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                self.links.push((dest_url.to_string(), self.line.len()));
            }
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::HtmlBlock => self.flush(),
            TagEnd::Heading(_) => {
                self.flush();
                self.bold -= 1;
                self.heading = false;
            }
            TagEnd::BlockQuote(_) => self.quotes -= 1,
            TagEnd::CodeBlock => {
                self.flush();
                self.code = false;
            }
            TagEnd::List(_) => {
                self.lists.pop();
            }
            TagEnd::Item => {
                if self.marker.is_some() {
                    self.emit();
                }
                self.flush();
                self.indents.pop();
            }
            TagEnd::TableHead => self.bold -= 1,
            TagEnd::TableCell => {
                let cell = std::mem::take(&mut self.line);
                if let Some(row) = self.table.last_mut() {
                    row.push(cell);
                }
            }
            TagEnd::Table => {
                self.in_table = false;
                self.lay_out_table();
            }
            TagEnd::Strong => self.bold -= 1,
            TagEnd::Emphasis => self.italic -= 1,
            TagEnd::Link | TagEnd::Image => {
                if let Some((url, start)) = self.links.pop() {
                    let shown: String = self.line.iter().skip(start).map(|(c, _)| c).collect();
                    if shown != url {
                        self.text(&format!(" ({url})"), dim());
                    }
                }
            }
            _ => {}
        }
    }

    fn style(&self) -> Style {
        let mut style = Style::new();
        if self.heading {
            // Not every terminal shows bold.
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        if self.bold > 0 {
            style = style.add_modifier(Modifier::BOLD);
        }
        if self.italic > 0 {
            style = style.add_modifier(Modifier::ITALIC);
        }
        style
    }

    /// Cleaned here and not before parsing, because an entity can stand for a control character.
    fn text(&mut self, text: &str, style: Style) {
        for c in clean(text).chars() {
            match c {
                '\n' if self.in_table => self.line.push((' ', style)),
                '\n' => self.emit(),
                c => self.line.push((c, style)),
            }
        }
    }

    /// Ends the text before a block, and sets the block apart unless it is in a list.
    fn block(&mut self) {
        self.flush();
        if self.rows.last().is_some_and(|r| r.line.width() > 0) && self.lists.is_empty() {
            self.rows.push(Row::default());
        }
    }

    fn flush(&mut self) {
        if !self.line.is_empty() {
            self.emit();
        }
    }

    fn indent(&self) -> usize {
        self.indents.iter().sum::<usize>() + if self.code { 2 } else { 0 }
    }

    /// Columns for text.
    fn room(&self) -> usize {
        self.width.saturating_sub(2 + 2 * self.quotes + self.indent()).max(1)
    }

    fn emit(&mut self) {
        let line = std::mem::take(&mut self.line);
        for (mut cells, joint) in wrap(&line, self.room()) {
            let mut margin = vec![Span::raw("  "), Span::styled("│ ".repeat(self.quotes), dim())];
            if let Some(marker) = self.marker.take() {
                // Text, so that a copied list is still a list.
                let marker = format!("{marker:>0$}", self.indents.iter().sum::<usize>());
                cells.splice(..0, marker.chars().map(|c| (c, dim())));
            } else {
                margin.push(Span::raw(" ".repeat(self.indent())));
            }
            self.rows.push(Row::new(margin, &cells, joint));
        }
    }

    fn lay_out_table(&mut self) {
        let table = std::mem::take(&mut self.table);
        let count = table.iter().map(Vec::len).max().unwrap_or(0);
        let widest = |i: usize| table.iter().filter_map(|row| row.get(i)).map(|c| columns_of(c)).max().unwrap_or(0);
        let mut widths: Vec<usize> = (0..count).map(widest).collect();
        let room = self.room().saturating_sub(3 * count.saturating_sub(1));
        while widths.iter().sum::<usize>() > room {
            match widths.iter_mut().max() {
                Some(widest) if *widest > 4 => *widest -= 1,
                _ => break,
            }
        }
        for (n, row) in table.iter().enumerate() {
            let cells: Vec<_> = row.iter().zip(&widths).map(|(cell, width)| wrap(cell, (*width).max(1))).collect();
            for i in 0..cells.iter().map(Vec::len).max().unwrap_or(0) {
                for (column, (cell, width)) in cells.iter().zip(&widths).enumerate() {
                    if column > 0 {
                        self.line.extend(" │ ".chars().map(|c| (c, dim())));
                    }
                    let part = cell.get(i).map_or(&[][..], |(cells, _)| cells);
                    self.line.extend(part);
                    if column + 1 < cells.len() {
                        let fill = width.saturating_sub(columns_of(part));
                        self.line.extend(std::iter::repeat_n((' ', Style::new()), fill));
                    }
                }
                self.emit();
            }
            if n == 0 {
                let rule = widths.iter().map(|w| "─".repeat(*w)).collect::<Vec<_>>().join("─┼─");
                self.line.extend(rule.chars().map(|c| (c, dim())));
                self.emit();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(rows: &[Row]) -> Vec<String> {
        rows.iter().map(|r| r.line.to_string().trim_end().to_owned()).collect()
    }

    fn all(rows: &[Row]) -> String {
        copy(rows.iter(), (0, 0), (rows.len() - 1, 1000))
    }

    #[test]
    fn hostile_text_is_made_visible() {
        assert_eq!(clean("a\x1b[2J\u{202e}\tb\r\n"), "a<U+001B>[2J<U+202E>    b<U+000D>\n");
        assert_eq!(shown(&markdown("a&#27;b `\x1b` [x](y\u{202e})", 80)), ["  a<U+001B>b <U+001B> x (y<U+202E>)"]);
    }

    #[test]
    fn wrapping() {
        let rows = |text: &str, width: usize| -> Vec<String> {
            plain(text, Span::raw("› "), Style::new(), width + 2).iter().map(|r| r.line.to_string()).collect()
        };
        assert_eq!(rows("one two  three", 8), ["› one two", "  three"]);
        assert_eq!(rows("  indented text", 10), ["›   indented", "  text"]);
        assert_eq!(rows("abcdefgh", 3), ["› abc", "  def", "  gh"]);
        assert_eq!(rows("ab 漢字漢字", 5), ["› ab", "  漢字", "  漢字"]);
        assert_eq!(rows("a\n\nb", 5), ["› a", "  ", "  b"]);
    }

    #[test]
    fn copying_undoes_wrapping_and_margins() {
        let text = "one two  three four\n    let abcdefghijklmnop = 1;";
        for width in 3..40 {
            assert_eq!(all(&plain(text, Span::raw("› "), Style::new(), width)), text, "{width}");
        }
        let rows = plain("one two three", Span::raw("› "), Style::new(), 9);
        assert_eq!(copy(rows.iter(), (0, 6), (1, 3)), "two th");
        assert_eq!(rows[0].highlight(columns(0, (0, 0), (1, 3))).spans.len(), 2);
    }

    #[test]
    fn renders_markdown() {
        let text = "# Head *x*\nSome **bold** `a_b` text\nand <script> more.\n\n- one two three four\n  - nested\n- two\n\n\
                    1. first\n\n   ```rust\n   let x;\n\n   y\n   ```\n2. second\n\n> quoted\n\n---\n[site](https://a.b) <https://c.d>";
        let rows = markdown(text, 20);
        assert_eq!(
            shown(&rows),
            [
                "  Head x",
                "",
                "  Some bold a_b text",
                "  and <script> more.",
                "",
                "  - one two three",
                "    four",
                "    - nested",
                "  - two",
                "",
                "  1. first",
                "       let x;",
                "",
                "       y",
                "  2. second",
                "",
                "  │ quoted",
                "",
                "  ──────────────────",
                "",
                "  site (https://a.b)",
                "  https://c.d",
            ]
        );
        assert!(all(&rows).contains("\n- one two three four\n  - nested\n- two\n\n1. first\nlet x;\n\ny\n2. second\n"));
    }

    #[test]
    fn links_files_that_exist() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "").unwrap();
        // The width breaks the second reference in two.
        let mut rows = markdown("`src/a.rs:3-9`, src/a.rs. `src/no.rs`", 22);
        link(&mut rows, &root, true);
        assert_eq!(shown(&rows), ["  src/a.rs:3-9,", "  src/a.rs. src/no.rs"]);
        let label = |row: usize, column| rows[row].cite(column).map(|c| c.label.as_str());
        assert_eq!([1, 2, 13, 14].map(|c| label(0, c)), [None, Some("src/a.rs:3"), Some("src/a.rs:3"), None]);
        assert_eq!([2, 9, 10, 12].map(|c| label(1, c)), [Some("src/a.rs"), Some("src/a.rs"), None, None]);
        let style = |text: &str| rows[1].line.spans.iter().find(|s| s.content == text).map(|s| s.style);
        assert_eq!((style("src/a.rs"), style("src/no.rs")), (Some(dim()), Some(teal())));

        let mut rows = plain("see src/a.rs:12", Span::raw("  "), Style::new(), 9);
        link(&mut rows, &root, false);
        assert_eq!(shown(&rows), ["  see", "  src/a.r", "  s:12"]);
        assert_eq!(rows[1].cite(5), rows[2].cite(4));
        assert_eq!(rows[2].cite(4).map(|c| c.line), Some(Some(12)));
        assert_eq!(rows[2].cite(6), None);
    }

    #[test]
    fn tables_fit_the_width() {
        let text = "| file | finding |\n|---|---|\n| a.rs | none |\n| b.rs | `eval` on user input |";
        assert_eq!(
            shown(&markdown(text, 80)),
            ["  file │ finding", "  ─────┼───────────────────", "  a.rs │ none", "  b.rs │ eval on user input"]
        );
        assert_eq!(
            shown(&markdown(text, 21)),
            ["  file │ finding", "  ─────┼─────────────", "  a.rs │ none", "  b.rs │ eval on user", "       │ input"]
        );
        for width in 0..12 {
            markdown(text, width);
        }
    }

    #[test]
    fn a_shade_reaches_the_edge_and_stays_when_marked() {
        use ratatui::widgets::Widget;
        let ground = Style::new().bg(ratatui::style::Color::Indexed(254));
        let mut row = plain("hi", Span::raw("> "), Style::new(), 10).remove(0);
        row.shade(ground);
        for line in [row.line.clone(), row.highlight(2..3)] {
            let area = ratatui::layout::Rect::new(0, 0, 10, 1);
            let mut buffer = ratatui::buffer::Buffer::empty(area);
            line.render(area, &mut buffer);
            assert!(buffer.content().iter().all(|c| Some(c.bg) == ground.bg), "{buffer:?}");
        }
    }
}
