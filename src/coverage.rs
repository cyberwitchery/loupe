//! Which lines of the target were shown to the model, and which the analyst marked as read. All of it comes from the
//! logs. A line counts only while the file still says what was shown.

use std::collections::HashMap;
use std::fmt::Write;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::cite;
use crate::message::Call;
use crate::reading::{Entry, Region};
use crate::tools::{cut, load, resolve};

/// How the model came to see a line, the strongest way last.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Shown {
    #[default]
    No,
    /// A search found it, or only the start of a long line was shown.
    Hit,
    /// A command printed it. This goes by the text, because a command does not say what it opens.
    Output,
    /// The read tool showed it.
    Read,
}

#[derive(Debug)]
pub struct File {
    pub path: String,
    pub lines: Vec<String>,
    pub shown: Vec<Shown>,
    pub yours: Vec<bool>,
    /// Why the file is not counted with the others.
    pub uncounted: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Tally {
    pub lines: usize,
    pub read: usize,
    pub output: usize,
    pub hit: usize,
    pub yours: usize,
    /// Neither read by the analyst nor shown to the model beyond a hit.
    pub open: usize,
}

impl std::ops::AddAssign for Tally {
    fn add_assign(&mut self, o: Self) {
        self.lines += o.lines;
        self.read += o.read;
        self.output += o.output;
        self.hit += o.hit;
        self.yours += o.yours;
        self.open += o.open;
    }
}

/// A share that says neither none nor all unless that is so.
pub fn percent(part: usize, of: usize) -> String {
    match (part * 100).checked_div(of) {
        None => "-".into(),
        Some(0) if part > 0 => "<1%".into(),
        Some(n) => format!("{n}%"),
    }
}

impl File {
    fn new(path: String, text: &str, uncounted: Option<&'static str>) -> Self {
        let lines: Vec<String> = text.lines().map(str::to_owned).collect();
        let (shown, yours) = (vec![Shown::No; lines.len()], vec![false; lines.len()]);
        Self { path, lines, shown, yours, uncounted }
    }

    fn see(&mut self, line: usize, how: Shown) {
        self.shown[line] = self.shown[line].max(how);
    }

    fn is_open(&self, line: usize) -> bool {
        !self.yours[line] && self.shown[line] < Shown::Output
    }

    pub fn tally(&self) -> Tally {
        let count = |how| self.shown.iter().filter(|s| **s == how).count();
        Tally {
            lines: self.lines.len(),
            read: count(Shown::Read),
            output: count(Shown::Output),
            hit: count(Shown::Hit),
            yours: self.yours.iter().filter(|y| **y).count(),
            open: (0..self.lines.len()).filter(|i| self.is_open(*i)).count(),
        }
    }

    /// The open parts, as lines counted from 1. Blank lines alone are not a part.
    fn gaps(&self) -> Vec<Range<usize>> {
        let lines: Vec<usize> = (0..self.lines.len()).filter(|i| self.is_open(*i)).collect();
        let runs = lines.chunk_by(|a, b| a + 1 == *b);
        runs.filter(|run| run.iter().any(|i| !self.lines[*i].trim().is_empty()))
            .map(|run| run[0] + 1..run[run.len() - 1] + 1)
            .collect()
    }

    /// Where the region is now: where it was, or the one other place that has the same text.
    pub fn locate(&self, region: &Region) -> Option<usize> {
        let (from, lines) = (region.from.checked_sub(1)?, &region.lines);
        if lines.is_empty() {
            return None;
        }
        if self.lines.get(from..from + lines.len()).is_some_and(|l| l == &lines[..]) {
            return Some(from);
        }
        let mut found = self.lines.windows(lines.len()).enumerate().filter(|(_, l)| *l == &lines[..]);
        found.next().map(|(at, _)| at).filter(|_| found.next().is_none())
    }
}

/// Files that nobody reads line by line. They are listed on their own, so that they neither hide nor pad anything.
fn uncounted(path: &str, text: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    const LOCKS: [&str; 11] = [
        "Cargo.lock",
        "package-lock.json",
        "npm-shrinkwrap.json",
        "yarn.lock",
        "pnpm-lock.yaml",
        "go.sum",
        "poetry.lock",
        "uv.lock",
        "Gemfile.lock",
        "composer.lock",
        "flake.lock",
    ];
    if LOCKS.contains(&name) {
        return Some("lockfile");
    }
    if path.split('/').rev().skip(1).any(|dir| matches!(dir, "vendor" | "node_modules" | "third_party")) {
        return Some("vendored");
    }
    let generated = [".min.js", ".min.css", ".map", ".cdx.json", ".spdx.json"].iter().any(|end| name.ends_with(end))
        || text.lines().take(5).any(|l| l.contains("@generated") || l.contains("DO NOT EDIT"));
    generated.then_some("generated")
}

fn hash(line: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    line.hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug)]
pub struct Coverage {
    root: PathBuf,
    pub files: Vec<File>,
    by_path: HashMap<String, usize>,
    /// Where each line of text occurs, by its hash.
    index: HashMap<u64, Vec<(usize, usize)>>,
    /// Files that git ignores.
    ignored: usize,
    /// Binary, too large or unreadable.
    unread: Vec<String>,
    pub sessions: usize,
}

impl Coverage {
    /// The files of the target, with nothing seen yet. `root` must be canonical.
    pub fn scan(root: &Path) -> Self {
        let walk = |filter: bool| {
            ignore::WalkBuilder::new(root)
                .standard_filters(false)
                .git_ignore(filter)
                .git_exclude(filter)
                .parents(filter)
                .filter_entry(|e| e.file_name() != ".git")
                .sort_by_file_name(|a, b| a.cmp(b))
                .build()
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
        };
        let mut all = Self {
            root: root.into(),
            files: Vec::new(),
            by_path: HashMap::new(),
            index: HashMap::new(),
            ignored: 0,
            unread: Vec::new(),
            sessions: 0,
        };
        let mut kept = 0;
        for entry in walk(true) {
            kept += 1;
            let path = entry.path().strip_prefix(root).unwrap_or(entry.path()).display().to_string();
            match load(entry.path()) {
                Ok(text) => {
                    let uncounted = uncounted(&path, &text);
                    all.push(File::new(path, &text, uncounted));
                }
                Err(_) => all.unread.push(path),
            }
        }
        all.ignored = walk(false).count().saturating_sub(kept);
        all
    }

    fn push(&mut self, file: File) -> usize {
        let at = self.files.len();
        for (i, line) in file.lines.iter().enumerate() {
            self.index.entry(hash(line.trim_end())).or_default().push((at, i));
        }
        self.by_path.insert(file.path.clone(), at);
        self.files.push(file);
        at
    }

    /// The file at a path as a call or a citation gives it. One that git ignores joins once somebody opens it.
    pub fn file(&mut self, path: &str) -> Option<usize> {
        let full = resolve(&self.root, path).ok().filter(|p| p.is_file())?;
        let path = full.strip_prefix(&self.root).ok()?.display().to_string();
        if let Some(at) = self.by_path.get(&path) {
            return Some(*at);
        }
        let text = load(&full).ok()?;
        self.ignored = self.ignored.saturating_sub(1);
        Some(self.push(File::new(path, &text, Some("ignored by git"))))
    }

    /// Counts what a call showed.
    pub fn add(&mut self, call: &Call, output: &str) {
        match call.name.as_str() {
            "read" => {
                let Some(file) = call.args["path"].as_str().and_then(|p| self.file(p)) else { return };
                let file = &mut self.files[file];
                for (number, text) in output.lines().filter_map(|l| l.split_once('\t')) {
                    let Some(at) = number.parse::<usize>().ok().and_then(|n| n.checked_sub(1)) else { continue };
                    let Some(line) = file.lines.get(at) else { continue };
                    if line == text {
                        file.see(at, Shown::Read);
                    } else if cut(line) == text {
                        file.see(at, Shown::Hit);
                    }
                }
            }
            "search" => {
                static HIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+?):(\d+): (.*)$").unwrap());
                for hit in output.lines().filter_map(|l| HIT.captures(l)) {
                    let Some(file) = self.file(&hit[1]) else { continue };
                    let at = hit[2].parse::<usize>().unwrap_or(0).wrapping_sub(1);
                    if self.files[file].lines.get(at).is_some_and(|l| cut(l) == hit[3]) {
                        self.files[file].see(at, Shown::Hit);
                    }
                }
            }
            "exec" => self.output(call.args["command"].as_str().unwrap_or_default(), output),
            _ => {}
        }
    }

    fn output(&mut self, command: &str, output: &str) {
        let out: Vec<&str> = output.lines().map(str::trim_end).collect();
        let mut named = None;
        let mut i = 0;
        while i < out.len() {
            if let Some((file, start, len)) = self.run(&out[i..]) {
                (start..start + len).for_each(|at| self.files[file].see(at, Shown::Output));
                i += len;
                continue;
            }
            if let Some((file, at)) = self.numbered(out[i], command, &mut named) {
                self.files[file].see(at, Shown::Output);
            }
            i += 1;
        }
    }

    /// The part of a file that this output starts with: at least three lines, or one that occurs nowhere else.
    fn run(&self, out: &[&str]) -> Option<(usize, usize, usize)> {
        // Such as a lone brace. It counts when it follows a line that can be told apart.
        if out[0].trim().len() < 3 {
            return None;
        }
        let places = self.index.get(&hash(out[0])).filter(|p| p.len() <= 100)?;
        let length = |&(file, start): &(usize, usize)| {
            let lines = &self.files[file].lines[start..];
            lines.iter().zip(out).take_while(|(line, out)| line.trim_end() == **out).count()
        };
        let longest = places.iter().map(length).max()?;
        let mut best = places.iter().filter(|p| length(p) == longest);
        let (file, start) = *best.next()?;
        let sure = longest >= 3 || longest > 0 && places.len() == 1 && out[0].trim().len() >= 12;
        (sure && best.next().is_none()).then_some((file, start, longest))
    }

    /// The line that `grep -n` or `cat -n` shows.
    fn numbered(&self, line: &str, command: &str, named: &mut Option<Vec<usize>>) -> Option<(usize, usize)> {
        static NUMBERED: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^(?:([^\s:]+):)?\s*(\d{1,9})[:\t-](.*)$").unwrap());
        let found = NUMBERED.captures(line)?;
        let (at, text) = (found[2].parse::<usize>().ok()?.checked_sub(1)?, found[3].trim());
        let is = |file: &usize| !text.is_empty() && self.files[*file].lines.get(at).is_some_and(|l| l.trim() == text);
        if let Some(path) = found.get(1) {
            let path = path.as_str();
            let path = path.strip_prefix("/target/").or(path.strip_prefix("./")).unwrap_or(path);
            return self.by_path.get(path).copied().filter(is).map(|file| (file, at));
        }
        let named = named.get_or_insert_with(|| {
            (0..self.files.len()).filter(|f| cite::reads(command, &self.files[*f].path)).collect()
        });
        let mut files = named.iter().copied().filter(is);
        files.next().filter(|_| files.next().is_none()).map(|file| (file, at))
    }

    /// Counts what the analyst marked as read, or no longer does.
    pub fn mark(&mut self, region: &Region, read: bool) {
        let Some(file) = self.file(&region.path) else { return };
        let file = &mut self.files[file];
        if let Some(at) = file.locate(region) {
            file.yours[at..at + region.lines.len()].fill(read);
        }
    }

    /// Everything that the logs of an engagement show.
    pub fn of(root: &Path, sessions: &[Vec<(Call, String)>], reading: &[Entry]) -> Self {
        let mut all = Self::scan(root);
        all.sessions = sessions.len();
        for (call, output) in sessions.iter().flatten() {
            all.add(call, output);
        }
        for entry in reading {
            if let Entry::Mark { region, read } = entry {
                all.mark(region, *read);
            }
        }
        all
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn total(&self) -> Tally {
        let mut total = Tally::default();
        self.files.iter().filter(|f| f.uncounted.is_none()).for_each(|f| total += f.tally());
        total
    }

    fn sorted(&self) -> Vec<&File> {
        let mut files: Vec<&File> = self.files.iter().collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files
    }

    /// For the model: what it was shown, so that it need not go by memory.
    pub fn summary(&self) -> String {
        let total = self.total();
        let seen = total.read + total.output;
        let mut out = format!(
            "in this session you were shown {seen} of {} lines ({}). per file: lines from read, lines in command \
             output, all lines\n",
            total.lines,
            percent(seen, total.lines)
        );
        let (mut closed, mut other) = (Vec::new(), Vec::new());
        for file in self.sorted() {
            let t = file.tally();
            match (file.uncounted, t.read + t.output) {
                (Some(_), 0) => other.push(file.path.as_str()),
                (None, 0) if t.lines > 0 => closed.push(file.path.as_str()),
                (_, 0) => {}
                _ => _ = writeln!(out, "{}: {}, {}, {}", file.path, t.read, t.output, t.lines),
            }
        }
        if !closed.is_empty() {
            _ = writeln!(out, "not shown, apart from search hits: {}", closed.join(", "));
        }
        if !other.is_empty() {
            _ = writeln!(out, "not shown, and vendored, generated or a lockfile: {}", other.join(", "));
        }
        out
    }

    /// A section for the analyst's report, in markdown.
    pub fn report(&self) -> String {
        let total = self.total();
        let share = |part| format!("{part} ({})", percent(part, total.lines));
        let counted: Vec<&File> = self.sorted().into_iter().filter(|f| f.uncounted.is_none()).collect();
        let mut out = format!(
            "## Coverage\n\nThe target has {} text files with {} lines that count here.\n\n\
             | | lines |\n| --- | --- |\n\
             | read by the analyst | {} |\n\
             | shown to the model by reading the file | {} |\n\
             | shown to the model only in the output of a command | {} |\n\
             | shown to the model only as a search hit or in part | {} |\n\
             | not examined | {} |\n\n\
             The analyst's lines are those they marked as read. The model's come from the logs of {} session{}. That a \
             line was shown to the model does not mean that the model understood it. A line that has changed since \
             does not count. Lines in the output of a command are matched by their text, so some may be missing.\n\n",
            counted.len(),
            total.lines,
            share(total.yours),
            share(total.read),
            share(total.output),
            share(total.hit),
            share(total.open),
            self.sessions,
            if self.sessions == 1 { "" } else { "s" },
        );
        out.push_str("### Not examined\n\nNeither read by the analyst nor shown to the model beyond search hits.\n\n");
        let mut none = true;
        for file in &counted {
            let gaps = file.gaps();
            if gaps.is_empty() {
                continue;
            }
            none = false;
            let t = file.tally();
            if t.open == t.lines {
                _ = writeln!(out, "- `{}`: all {} lines", file.path, t.lines);
                continue;
            }
            let gaps: Vec<String> = gaps
                .iter()
                .map(|g| if g.start == g.end { g.start.to_string() } else { format!("{}-{}", g.start, g.end) })
                .collect();
            _ = writeln!(out, "- `{}`: {} of {} lines: {}", file.path, t.open, t.lines, gaps.join(", "));
        }
        if none {
            out.push_str("Nothing.\n");
        }
        out.push_str("\n### Not counted\n\n");
        for file in self.sorted() {
            if let Some(why) = file.uncounted {
                let t = file.tally();
                let seen = t.lines - t.open;
                _ = writeln!(out, "- `{}`: {why}, {seen} of {} lines examined", file.path, t.lines);
            }
        }
        for path in &self.unread {
            _ = writeln!(out, "- `{path}`: binary, over 4 MiB or unreadable");
        }
        _ = writeln!(out, "- {} files that git ignores and nobody opened", self.ignored);
        out
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn target() -> (tempfile::TempDir, Coverage) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("src/a.py"), "def one():\n    return first\n\ndef two():\n    return second\n")
            .unwrap();
        std::fs::write(root.join("src/b.py"), "x = 1\ny = 2\nz = 3\n").unwrap();
        std::fs::write(root.join("Cargo.lock"), "a\nb\n").unwrap();
        std::fs::write(root.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(root.join(".env"), "KEY=1\n").unwrap();
        std::fs::write(root.join("logo"), [0u8, 1]).unwrap();
        let coverage = Coverage::scan(&root);
        (tmp, coverage)
    }

    fn call(name: &str, args: serde_json::Value) -> Call {
        Call { id: String::new(), name: name.into(), args }
    }

    fn shown(c: &mut Coverage, path: &str) -> Vec<Shown> {
        let file = c.file(path).unwrap();
        c.files[file].shown.clone()
    }

    fn exec(c: &mut Coverage, command: &str, output: &str) {
        c.add(&call("exec", json!({"command": command})), output);
    }

    use Shown::{Hit, No, Output, Read};

    #[test]
    fn the_ways_a_line_is_shown_stay_apart() {
        let (_tmp, mut c) = target();
        c.add(
            &call("search", json!({"pattern": "return"})),
            "src/a.py:2:     return first\nsrc/a.py:5:     return second\n",
        );
        c.add(
            &call("read", json!({"path": "/target/src/a.py"})),
            "1\tdef one():\n2\t    return first\n[lines 1 to 2 of 5]\n",
        );
        assert_eq!(shown(&mut c, "src/a.py"), [Read, Read, No, No, Hit]);
        assert_eq!(c.total(), Tally { lines: 9, read: 2, output: 0, hit: 1, yours: 0, open: 7 });
    }

    #[test]
    fn output_counts_only_where_it_can_be_told_apart() {
        let (_tmp, mut c) = target();
        exec(&mut c, "cat src/b.py", "x = 1\ny = 2\nz = 3\n[exit 0]\n");
        assert_eq!(shown(&mut c, "src/b.py"), [Output; 3]);
        // Short and alone, this could be anything.
        let (_tmp, mut c) = target();
        exec(&mut c, "echo", "y = 2\n");
        assert_eq!(shown(&mut c, "src/b.py"), [No; 3]);
        exec(&mut c, "tail -1 src/a.py", "    return second\n");
        assert_eq!(shown(&mut c, "src/a.py"), [No, No, No, No, Output]);
        exec(&mut c, "grep -n y src/b.py; grep -rn x .", "2:y = 2\n./src/b.py:1:x = 1\n3:not z\n");
        assert_eq!(shown(&mut c, "src/b.py"), [Output, Output, No]);
    }

    #[test]
    fn a_changed_line_no_longer_counts() {
        let (_tmp, mut c) = target();
        c.add(&call("read", json!({"path": "src/b.py"})), "1\tx = 1\n2\ty = 9\n");
        assert_eq!(shown(&mut c, "src/b.py"), [Read, No, No]);
        // What was marked is found again where it moved to, but not once it reads differently.
        let region = |from, lines: &[&str]| Region {
            path: "src/a.py".into(),
            from,
            lines: lines.iter().map(|l| (*l).to_owned()).collect(),
        };
        c.mark(&region(1, &["def two():", "    return second"]), true);
        c.mark(&region(1, &["def one():", "    return changed"]), true);
        let file = c.file("src/a.py").unwrap();
        assert_eq!(c.files[file].yours, [false, false, false, true, true]);
        c.mark(&region(5, &["    return second"]), false);
        assert_eq!(c.files[file].yours, [false, false, false, true, false]);
    }

    #[test]
    fn a_long_line_that_was_cut_is_not_read() {
        let (tmp, _) = target();
        let line = "x".repeat(600);
        std::fs::write(tmp.path().join("long"), &line).unwrap();
        let mut c = Coverage::scan(&tmp.path().canonicalize().unwrap());
        c.add(&call("read", json!({"path": "long"})), &format!("1\t{}\n", cut(&line)));
        assert_eq!(shown(&mut c, "long"), [Hit]);
    }

    #[test]
    fn the_report_names_what_is_open_and_what_is_left_out() {
        let (_tmp, mut c) = target();
        c.add(&call("read", json!({"path": "src/a.py"})), "1\tdef one():\n2\t    return first\n");
        let lines = vec!["x = 1".into(), "y = 2".into(), "z = 3".into()];
        c.mark(&Region { path: "src/b.py".into(), from: 1, lines }, true);
        let report = c.report();
        assert!(report.contains("| read by the analyst | 3 (33%) |"), "{report}");
        assert!(report.contains("- `src/a.py`: 3 of 5 lines: 3-5\n") && !report.contains("- `src/b.py`"), "{report}");
        assert!(report.contains("- `Cargo.lock`: lockfile, 0 of 2 lines") && report.contains("- `logo`: binary"));
        assert!(report.contains("- 1 files that git ignores"), "{report}");
        // Once opened, an ignored file is named.
        c.add(&call("read", json!({"path": ".env"})), "1\tKEY=1\n");
        assert!(c.report().contains("- `.env`: ignored by git, 1 of 1 lines") && c.report().contains("- 0 files"));
        assert!(c.summary().contains("src/a.py: 2, 0, 5") && c.summary().contains("search hits: .gitignore, src/b.py"));
    }

    #[test]
    fn shares_do_not_round_to_none() {
        assert_eq!([percent(1, 1000), percent(0, 9), percent(999, 1000), percent(0, 0)], ["<1%", "0%", "99%", "-"]);
    }
}
