//! What the analyst did while reading: the parts they marked, and the notes in the margin. It is one append-only file
//! per engagement, next to the logs, because reading goes on across sessions.

use std::fs::{DirBuilder, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Lines of a file, with their text, so that they can be found again after the file has changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Region {
    pub path: String,
    /// The first line, counted from 1.
    pub from: usize,
    pub lines: Vec<String>,
}

impl Region {
    pub fn label(&self) -> String {
        match self.lines.len() {
            0 | 1 => format!("{}:{}", self.path, self.from),
            n => format!("{}:{}-{}", self.path, self.from, self.from + n - 1),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Note {
    pub region: Region,
    pub question: String,
    pub answer: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "lowercase")]
pub enum Entry {
    Mark {
        region: Region,
        /// False takes an earlier mark back.
        read: bool,
    },
    Note(Note),
}

#[derive(Debug)]
pub struct Reading {
    path: PathBuf,
}

impl Reading {
    pub fn new(dir: &Path, name: &str) -> Self {
        Self { path: dir.join("logs").join(format!("{name}-reading.jsonl")) }
    }

    pub fn load(&self) -> Result<Vec<Entry>> {
        let text = match std::fs::read_to_string(&self.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            text => text.with_context(|| format!("cannot read {}", self.path.display()))?,
        };
        let mut entries = Vec::new();
        for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.is_empty()) {
            match serde_json::from_str(line) {
                Ok(entry) => entries.push(entry),
                // A crash can leave the last line unfinished.
                Err(_) if i + 1 == text.lines().count() && !text.ends_with('\n') => {}
                Err(e) => return Err(e).with_context(|| format!("{} is damaged, line {}", self.path.display(), i + 1)),
            }
        }
        Ok(entries)
    }

    pub fn add(&self, entry: &Entry) -> Result<()> {
        let write = || -> Result<()> {
            DirBuilder::new().recursive(true).mode(0o700).create(self.path.parent().context("no directory")?)?;
            let mut file = OpenOptions::new().read(true).append(true).create(true).mode(0o600).open(&self.path)?;
            let mut line = serde_json::to_string(entry)?;
            line.push('\n');
            if file.seek(SeekFrom::End(0))? > 0 {
                let mut last = [0];
                file.seek(SeekFrom::End(-1))?;
                file.read_exact(&mut last)?;
                if last != *b"\n" {
                    // Cuts off what a crash left, so that it does not count as damage in the middle.
                    let text = std::fs::read(&self.path)?;
                    file.set_len(text.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1) as u64)?;
                }
            }
            Ok(file.write_all(line.as_bytes())?)
        };
        write().with_context(|| format!("cannot write {}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn survives_an_unfinished_line() {
        let tmp = tempfile::tempdir().unwrap();
        let reading = Reading::new(tmp.path(), "acme");
        assert_eq!(reading.load().unwrap(), []);
        let region = Region { path: "a".into(), from: 2, lines: vec!["x".into(), "y".into()] };
        assert_eq!(region.label(), "a:2-3");
        let mark = Entry::Mark { region: region.clone(), read: true };
        let note = Entry::Note(Note { region, question: "why?".into(), answer: "because".into() });
        reading.add(&mark).unwrap();
        let mut file = OpenOptions::new().append(true).open(&reading.path).unwrap();
        file.write_all(b"{\"kind\":\"no").unwrap();
        assert_eq!(reading.load().unwrap(), std::slice::from_ref(&mark));
        reading.add(&note).unwrap();
        assert_eq!(reading.load().unwrap(), [mark, note]);
        file.write_all(b"nonsense\n").unwrap();
        assert!(format!("{:#}", reading.load().unwrap_err()).contains("damaged, line 3"));
    }
}
