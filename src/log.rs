//! One append-only JSONL file per session. It holds every request as it was sent, and it is all that is needed to
//! resume the session.

use std::collections::{BTreeMap, HashSet};
use std::fs::{DirBuilder, File, OpenOptions, TryLockError};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::message::{Call, Message};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Setup {
    pub engagement: String,
    pub target: PathBuf,
    pub url: String,
    pub model: String,
    pub exec_image: Option<String>,
    /// Set if it is not docker's default.
    #[serde(default)]
    pub exec_runtime: Option<String>,
    /// MCP servers, with their name and version.
    #[serde(default)]
    pub mcp: BTreeMap<String, String>,
    pub loupe: String,
}

/// Everything before this entry was copied from another session, which goes on in its own way.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Branch {
    /// File name of the other session's log.
    pub from: String,
    /// How many of its entries this session shares. Requests are counted, but not copied.
    pub entries: usize,
    /// Calls the other session made later that may have changed something outside of it.
    pub left_behind: Vec<String>,
    /// Tokens the other session used after that, which count here as well.
    #[serde(default)]
    pub spent: usize,
    pub setup: Setup,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "lowercase")]
pub enum Entry {
    Session(Setup),
    Resume(Setup),
    Branch(Branch),
    User(String),
    Request(Value),
    Reply {
        message: Message,
        #[serde(default)]
        notes: Vec<String>,
        prompt_tokens: usize,
        #[serde(default)]
        cached_tokens: usize,
        output_tokens: usize,
    },
    Tool {
        call: Call,
        output: String,
        failed: bool,
    },
    /// The summary that took the place of the conversation, apart from its last `keep` messages.
    Summary {
        text: String,
        keep: usize,
        prompt_tokens: usize,
        #[serde(default)]
        cached_tokens: usize,
        output_tokens: usize,
    },
    /// What the analyst said when asked whether a call may run.
    Answer {
        call: String,
        allowed: bool,
    },
    /// The unfinished answer of a request that failed; the error follows.
    Partial(String),
    /// The analyst stopped the turn; holds the unfinished answer.
    Stopped(String),
    Error(String),
    /// An entry of an aside, which is no part of the conversation.
    Aside {
        id: usize,
        entry: Box<Entry>,
    },
}

impl Entry {
    fn is_request(&self) -> bool {
        match self {
            Self::Aside { entry, .. } => entry.is_request(),
            entry => matches!(entry, Self::Request(_)),
        }
    }

    /// Tokens used, with cached ones at a tenth.
    pub fn spent(&self) -> usize {
        match self {
            Self::Reply { prompt_tokens, cached_tokens, output_tokens, .. }
            | Self::Summary { prompt_tokens, cached_tokens, output_tokens, .. } => {
                prompt_tokens.saturating_sub(*cached_tokens) + cached_tokens / 10 + output_tokens
            }
            Self::Branch(branch) => branch.spent,
            Self::Aside { entry, .. } => entry.spent(),
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Line {
    ms: u64,
    #[serde(flatten)]
    pub entry: Entry,
}

#[derive(Debug)]
pub struct Log {
    file: File,
    pub path: PathBuf,
    /// How many entries the log has. The next one gets this position.
    pub len: usize,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

impl Log {
    pub fn create(dir: &Path, name: &str) -> Result<Self> {
        let dir = dir.join("logs");
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let path = dir.join(format!("{name}-{}.jsonl", now()));
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("cannot create {}", path.display()))?;
        Self::lock(file, path)
    }

    /// Opens a session to continue it, and returns what it holds.
    pub fn open(path: PathBuf) -> Result<(Self, Vec<Entry>)> {
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        // Lock before reading, so nothing is added in between.
        let mut log = Self::lock(file, path)?;
        let mut text = String::new();
        log.file.read_to_string(&mut text).with_context(|| format!("cannot read {}", log.path.display()))?;
        let lines = parse(&text).with_context(|| format!("{} is damaged", log.path.display()))?;
        if !text.is_empty() && !text.ends_with('\n') {
            log.file.write_all(b"\n")?;
        }
        log.len = lines.len();
        Ok((log, lines.into_iter().map(|l| l.entry).collect()))
    }

    /// The logs of this engagement, the one used last at the end.
    fn all(dir: &Path, name: &str) -> Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(dir.join("logs")).into_iter().flatten() {
            let entry = entry?;
            let file = entry.file_name();
            let stamp = file.to_str().and_then(|f| f.strip_prefix(name)?.strip_prefix('-')?.strip_suffix(".jsonl"));
            if stamp.is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())) {
                found.push((entry.metadata()?.modified()?, entry.path()));
            }
        }
        found.sort();
        Ok(found.into_iter().map(|(_, path)| path).collect())
    }

    /// Every question asked in this engagement, once, by when it was last asked. Lines that cannot be read are left
    /// out, since this is only a convenience.
    pub fn questions(dir: &Path, name: &str) -> Result<Vec<String>> {
        let mut found = Vec::new();
        for path in Self::all(dir, name)? {
            let Ok(file) = File::open(&path) else { continue };
            // Requests are long, so look before parsing. Inside their text the quotes would be escaped.
            for line in BufReader::new(file).lines().map_while(Result::ok).filter(|l| l.contains(r#""kind":"user""#)) {
                if let Ok(Line { ms, entry: Entry::User(text) }) = serde_json::from_str(&line) {
                    found.push((ms, text));
                }
            }
        }
        found.sort();
        let mut seen = HashSet::new();
        let mut questions: Vec<String> =
            found.into_iter().rev().map(|(_, text)| text).filter(|t| seen.insert(t.clone())).collect();
        questions.reverse();
        Ok(questions)
    }

    /// Every call of this engagement with its result, by session. Sessions without any are left out.
    pub fn calls(dir: &Path, name: &str) -> Result<Vec<Vec<(Call, String)>>> {
        let mut sessions = Vec::new();
        for path in Self::all(dir, name)? {
            let file = File::open(&path).with_context(|| format!("cannot open {}", path.display()))?;
            let mut calls = Vec::new();
            for line in BufReader::new(file).lines() {
                let line = line.with_context(|| format!("cannot read {}", path.display()))?;
                // As above: requests are long, so look before parsing.
                if line.contains(r#""kind":"tool""#)
                    && let Ok(Line { entry, .. }) = serde_json::from_str(&line)
                    && let Entry::Tool { call, output, .. } =
                        if let Entry::Aside { entry, .. } = entry { *entry } else { entry }
                {
                    calls.push((call, output));
                }
            }
            if !calls.is_empty() {
                sessions.push(calls);
            }
        }
        Ok(sessions)
    }

    /// The session of this engagement that was used last, leaving out those in which nothing was asked.
    pub fn latest(dir: &Path, name: &str) -> Result<PathBuf> {
        for path in Self::all(dir, name)?.into_iter().rev() {
            if read(&path)?.iter().any(|l| matches!(l.entry, Entry::User(_))) {
                return Ok(path);
            }
        }
        bail!("{name} has no session to resume")
    }

    fn lock(file: File, path: PathBuf) -> Result<Self> {
        match file.try_lock() {
            Ok(()) => Ok(Self { file, path, len: 0 }),
            Err(TryLockError::WouldBlock) => bail!("{} is open in another loupe", path.display()),
            Err(TryLockError::Error(e)) => Err(e).with_context(|| format!("cannot lock {}", path.display())),
        }
    }

    pub fn write(&mut self, entry: Entry) -> Result<()> {
        let mut line = serde_json::to_string(&Line { ms: now(), entry })?;
        line.push('\n');
        self.file.write_all(line.as_bytes()).context("cannot write the log")?;
        self.len += 1;
        Ok(())
    }

    /// Starts a log that begins with these lines, without their requests.
    pub fn branch(dir: &Path, name: &str, lines: &[Line]) -> Result<Self> {
        let mut log = Self::create(dir, name)?;
        let mut text = String::new();
        for line in lines.iter().filter(|l| !l.entry.is_request()) {
            text.push_str(&serde_json::to_string(line)?);
            text.push('\n');
            log.len += 1;
        }
        log.file.write_all(text.as_bytes()).context("cannot write the log")?;
        Ok(log)
    }
}

/// Closing the file is not enough: a program that is being started at that moment holds a copy of it, and with it the
/// lock.
impl Drop for Log {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

pub fn read(path: &Path) -> Result<Vec<Line>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    parse(&text).with_context(|| format!("{} is damaged", path.display()))
}

/// A crash can leave the last line unfinished. Such a line is skipped, but only where a session ended: at the end of
/// the file, or right before it was resumed. Anywhere else the log was damaged some other way.
fn parse(text: &str) -> Result<Vec<Line>> {
    let mut lines = Vec::new();
    let mut unfinished = None;
    for (i, line) in text.lines().enumerate() {
        let parsed = serde_json::from_str::<Line>(line);
        if let Some((at, error)) = unfinished.take()
            && !matches!(&parsed, Ok(Line { entry: Entry::Resume(_), .. }))
        {
            return Err(error).with_context(|| format!("line {at}"));
        }
        match parsed {
            Ok(line) => lines.push(line),
            Err(e) => unfinished = Some((i + 1, e)),
        }
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn setup() -> Setup {
        Setup {
            engagement: "a".into(),
            target: "/t".into(),
            url: "u".into(),
            model: "m".into(),
            exec_image: None,
            exec_runtime: None,
            mcp: BTreeMap::new(),
            loupe: "0".into(),
        }
    }

    #[test]
    fn an_unfinished_line_is_skipped_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = Log::create(tmp.path(), "a").unwrap();
        let path = log.path.clone();
        log.write(Entry::User("one".into())).unwrap();
        log.file.write_all(b"{\"ms\":1,\"kind\":\"us").unwrap();
        drop(log);

        let (mut log, entries) = Log::open(path.clone()).unwrap();
        assert_eq!(entries, [Entry::User("one".into())]);
        log.write(Entry::Resume(setup())).unwrap();
        drop(log);
        let (mut log, entries) = Log::open(path.clone()).unwrap();
        assert_eq!(entries, [Entry::User("one".into()), Entry::Resume(setup())]);
        assert!(std::fs::read_to_string(&path).unwrap().contains("\"kind\":\"us\n"));

        log.file.write_all(b"garbage\n").unwrap();
        log.write(Entry::User("two".into())).unwrap();
        drop(log);
        let e = format!("{:#}", Log::open(path).unwrap_err());
        assert!(e.contains("damaged: line 4"), "{e}");
    }

    #[test]
    fn a_session_is_open_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let log = Log::create(tmp.path(), "a").unwrap();
        let e = Log::open(log.path.clone()).unwrap_err();
        assert!(e.to_string().contains("another loupe"), "{e}");
    }

    #[test]
    fn latest_is_the_last_one_used_that_has_a_question() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(Log::latest(tmp.path(), "a").unwrap_err().to_string().contains("no session"));
        let mut paths = Vec::new();
        // The second name is another engagement, and the last session was never used.
        for (name, asked) in [("a", true), ("a-2", true), ("a", true), ("a", false)] {
            let mut log = Log::create(tmp.path(), name).unwrap();
            if asked {
                log.write(Entry::User("q".into())).unwrap();
            }
            paths.push(log.path.clone());
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(Log::latest(tmp.path(), "a").unwrap(), paths[2]);
        Log::open(paths[0].clone()).unwrap().0.write(Entry::User("again".into())).unwrap();
        assert_eq!(Log::latest(tmp.path(), "a").unwrap(), paths[0]);
    }

    #[test]
    fn questions_come_from_all_sessions_of_the_engagement() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, texts) in [("a", ["one", "two"]), ("b", ["other", "client"]), ("a", ["three", "one"])] {
            let mut log = Log::create(tmp.path(), name).unwrap();
            for text in texts {
                log.write(Entry::Request(serde_json::json!({"content": "\"kind\":\"user\""}))).unwrap();
                log.write(Entry::User(text.into())).unwrap();
                std::thread::sleep(Duration::from_millis(3));
            }
        }
        assert_eq!(Log::questions(tmp.path(), "a").unwrap(), ["two", "three", "one"]);
    }
}
