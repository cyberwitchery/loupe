//! Reading and searching the target. Nothing here writes or runs anything; see sandbox.rs for exec.

use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::bounded::Bounded;
use crate::message::Call;

const MAX_FILE: u64 = 4 * 1024 * 1024;
const MAX_LINE: usize = 500;
const MAX_LINES: usize = 400;
const MAX_MATCHES: usize = 200;
const SEARCH_TIME: Duration = Duration::from_secs(20);

#[derive(Clone)]
pub struct Tools {
    root: PathBuf,
    max_bytes: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    pattern: String,
    path: Option<String>,
}

impl Tools {
    /// `root` must be canonical. `max_bytes` bounds a single result.
    pub fn new(root: PathBuf, max_bytes: usize) -> Self {
        Self { root, max_bytes }
    }

    pub fn specs() -> Vec<Value> {
        vec![
            json!({"type": "function", "function": {
                "name": "read",
                "description": "Read a file of the target, or list a directory. Lines are numbered.",
                "parameters": {"type": "object", "required": ["path"], "properties": {
                    "path": {"type": "string", "description": "Path relative to the target; . is its root"},
                    "offset": {"type": "integer", "description": "First line, counted from 1"},
                    "limit": {"type": "integer", "description": "Number of lines, at most 400"}
                }}
            }}),
            json!({"type": "function", "function": {
                "name": "search",
                "description": "Search the target's files, hidden and ignored ones included, line by line. \
                                Returns path:line: text.",
                "parameters": {"type": "object", "required": ["pattern"], "properties": {
                    "pattern": {"type": "string", "description": "Rust regular expression"},
                    "path": {"type": "string", "description": "File or directory to search; default is all"}
                }}
            }}),
            json!({"type": "function", "function": {
                "name": "coverage",
                "description": "Which lines of each file you were shown in this session, as loupe counted them. Call it \
                                before you say what you read and what you did not.",
                "parameters": {"type": "object", "properties": {}}
            }}),
        ]
    }

    pub fn run(&self, call: &Call) -> Result<String> {
        match call.name.as_str() {
            "read" => self.read(serde_json::from_value(call.args.clone())?),
            "search" => self.search(serde_json::from_value(call.args.clone())?),
            other => bail!("there is no tool called {other}"),
        }
    }

    /// Keeps a result to the size that one may have.
    pub fn bound(&self, text: String) -> String {
        let mut bounded = Bounded::new(self.max_bytes);
        bounded.push(text.as_bytes());
        bounded.text()
    }

    fn relative<'a>(&self, path: &'a Path) -> std::path::Display<'a> {
        path.strip_prefix(&self.root).unwrap_or(path).display()
    }

    fn read(&self, args: ReadArgs) -> Result<String> {
        let path = resolve(&self.root, &args.path)?;
        if path.is_dir() {
            return self.list(&path);
        }
        let text = load(&path)?;
        let total = text.lines().count();
        let first = args.offset.unwrap_or(1).max(1);
        if total == 0 {
            return Ok("[empty file]".into());
        }
        ensure!(first <= total, "the file has only {total} lines");
        let limit = args.limit.unwrap_or(MAX_LINES).clamp(1, MAX_LINES);
        let mut out = String::new();
        let mut last = first;
        for (i, line) in text.lines().enumerate().skip(first - 1).take(limit) {
            let line = format!("{}\t{}\n", i + 1, cut(line));
            if !out.is_empty() && out.len() + line.len() > self.max_bytes {
                break;
            }
            out.push_str(&line);
            last = i + 1;
        }
        if first > 1 || last < total {
            out.push_str(&format!("[lines {first} to {last} of {total}]\n"));
        }
        Ok(out)
    }

    fn list(&self, dir: &Path) -> Result<String> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let mut name = entry.file_name().to_string_lossy().into_owned();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                name.push('/');
            } else if kind.is_symlink() {
                name.push_str(" (symlink)");
            }
            names.push(name);
        }
        names.sort();
        let total = names.len();
        let mut out = String::new();
        for (shown, name) in names.iter().enumerate() {
            if out.len() + name.len() > self.max_bytes {
                out.push_str(&format!("[{shown} of {total} entries]\n"));
                return Ok(out);
            }
            out.push_str(name);
            out.push('\n');
        }
        Ok(if out.is_empty() { "[empty directory]".into() } else { out })
    }

    fn search(&self, args: SearchArgs) -> Result<String> {
        let regex = Regex::new(&args.pattern)?;
        let start = resolve(&self.root, args.path.as_deref().unwrap_or("."))?;
        let began = Instant::now();
        let (mut out, mut matches, mut skipped, mut stopped) = (String::new(), 0, 0, None);
        let walk = ignore::WalkBuilder::new(start)
            .standard_filters(false)
            .filter_entry(|e| e.file_name() != ".git")
            .sort_by_file_name(|a, b| a.cmp(b))
            .build();
        'files: for entry in walk {
            if began.elapsed() > SEARCH_TIME {
                stopped = Some("the time limit");
                break;
            }
            let Ok(entry) = entry else {
                skipped += 1;
                continue;
            };
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Ok(text) = load(entry.path()) else {
                skipped += 1;
                continue;
            };
            for (i, line) in text.lines().enumerate().filter(|(_, l)| regex.is_match(l)) {
                let line = format!("{}:{}: {}\n", self.relative(entry.path()), i + 1, cut(line));
                if matches == MAX_MATCHES || out.len() + line.len() > self.max_bytes {
                    stopped = Some("the result limit");
                    break 'files;
                }
                out.push_str(&line);
                matches += 1;
            }
        }
        if matches == 0 {
            out.push_str("[no matches]\n");
        }
        if let Some(limit) = stopped {
            out.push_str(&format!("[stopped at {limit}, so there may be more; narrow the pattern or path]\n"));
        }
        if skipped > 0 {
            out.push_str(&format!("[{skipped} files not searched: binary, over 4 MiB or unreadable]\n"));
        }
        Ok(out)
    }
}

/// Resolves symlinks before checking, so a link cannot lead out of the target. `root` must be canonical.
pub fn resolve(root: &Path, path: &str) -> Result<PathBuf> {
    // Models mix up the tools: this is where exec has the target.
    let inside = Path::new(path).strip_prefix("/target").ok().filter(|_| !root.starts_with("/target"));
    let full =
        root.join(inside.unwrap_or(Path::new(path))).canonicalize().with_context(|| format!("cannot open {path}"))?;
    ensure!(full.starts_with(root), "{path} is outside the target");
    Ok(full)
}

/// Reads a text file. Anything but a regular file is refused, since reading a fifo or device could block forever.
pub fn load(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path)?;
    ensure!(meta.is_file(), "not a regular file");
    ensure!(meta.len() <= MAX_FILE, "the file is over 4 MiB");
    let mut bytes = Vec::new();
    File::open(path)?.take(MAX_FILE).read_to_end(&mut bytes)?;
    ensure!(!bytes.contains(&0), "the file is binary");
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn cut(line: &str) -> String {
    match line.char_indices().nth(MAX_LINE) {
        Some((end, _)) => format!("{} [line cut at {MAX_LINE} characters]", &line[..end]),
        None => line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target() -> (tempfile::TempDir, Tools) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("code");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(tmp.path().join("secret"), "outside").unwrap();
        std::fs::write(root.join("a.py"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(root.join(".env"), "KEY=two\n").unwrap();
        std::fs::write(root.join(".gitignore"), ".env\n").unwrap();
        std::fs::write(root.join("bin"), [0u8, 1, 2]).unwrap();
        std::os::unix::fs::symlink("../secret", root.join("link")).unwrap();
        (tmp, Tools::new(root, 10_000))
    }

    fn run(tools: &Tools, name: &str, args: Value) -> Result<String> {
        tools.run(&Call { id: String::new(), name: name.into(), args })
    }

    #[test]
    fn reads_a_range_and_says_so() {
        let (_tmp, t) = target();
        let out = run(&t, "read", json!({"path": "a.py", "offset": 2, "limit": 1})).unwrap();
        assert_eq!(out, "2\ttwo\n[lines 2 to 2 of 3]\n");
    }

    #[test]
    fn takes_the_paths_that_exec_shows() {
        let (_tmp, t) = target();
        assert!(run(&t, "read", json!({"path": "/target/a.py"})).unwrap().starts_with("1\tone"));
        assert!(run(&t, "read", json!({"path": "/target"})).unwrap().contains("a.py"));
        assert!(run(&t, "search", json!({"pattern": "three", "path": "/target"})).unwrap().starts_with("a.py:3"));
    }

    #[test]
    fn cannot_leave_the_target() {
        let (_tmp, t) = target();
        for path in ["../secret", "link", "/etc/hosts", "/target/../secret"] {
            let e = run(&t, "read", json!({"path": path})).unwrap_err();
            assert!(e.to_string().contains("outside the target"), "{path}: {e}");
        }
        assert!(run(&t, "search", json!({"pattern": "x", "path": ".."})).is_err());
        assert!(!run(&t, "search", json!({"pattern": "outside"})).unwrap().contains("link"));
    }

    #[test]
    fn search_covers_ignored_files_and_reports_skipped_ones() {
        let (_tmp, t) = target();
        let out = run(&t, "search", json!({"pattern": "two"})).unwrap();
        assert_eq!(out, ".env:1: KEY=two\na.py:2: two\n[1 files not searched: binary, over 4 MiB or unreadable]\n");
    }

    #[test]
    fn results_are_bounded_and_say_when_they_stop() {
        let (_tmp, mut t) = target();
        std::fs::write(t.root.join("big"), "match\n".repeat(1000)).unwrap();
        t.max_bytes = 300;
        let read = run(&t, "read", json!({"path": "big"})).unwrap();
        assert!(read.len() < 400 && read.contains("of 1000]"), "{read}");
        let search = run(&t, "search", json!({"pattern": "match"})).unwrap();
        assert!(search.len() < 500 && search.contains("there may be more"), "{search}");
    }
}
