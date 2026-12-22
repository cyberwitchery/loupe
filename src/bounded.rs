//! Output of programs, kept to a size.

use std::collections::VecDeque;
use std::sync::{Mutex, PoisonError};

use tokio::io::{AsyncRead, AsyncReadExt};

/// Keeps the start and the end of a stream and counts the rest, so endless output cannot fill the memory.
pub struct Bounded {
    half: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    dropped: usize,
}

impl Bounded {
    pub fn new(max: usize) -> Self {
        Self { half: max / 2, head: Vec::new(), tail: VecDeque::new(), dropped: 0 }
    }

    /// Reads to the end. What came so far can be looked at in the meantime, and stays if this is dropped.
    pub async fn fill(into: &Mutex<Self>, from: &mut (impl AsyncRead + Unpin)) -> std::io::Result<()> {
        let mut chunk = [0; 8192];
        loop {
            let n = from.read(&mut chunk).await?;
            if n == 0 {
                return Ok(());
            }
            into.lock().unwrap_or_else(PoisonError::into_inner).push(&chunk[..n]);
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        let (head, tail) = bytes.split_at(bytes.len().min(self.half - self.head.len()));
        self.head.extend_from_slice(head);
        self.tail.extend(tail);
        let extra = self.tail.len().saturating_sub(self.half);
        self.tail.drain(..extra);
        self.dropped += extra;
    }

    pub fn is_empty(&self) -> bool {
        self.head.is_empty()
    }

    /// How many bytes came.
    pub fn len(&self) -> usize {
        self.head.len() + self.tail.len() + self.dropped
    }

    /// The last lines, up to this many bytes.
    pub fn end(&self, max: usize) -> String {
        // Older bytes than those of the tail follow on it only if nothing was dropped.
        let head = if self.dropped == 0 { &self.head[..] } else { &[] };
        let all = head.len() + self.tail.len();
        let last: Vec<u8> = head.iter().chain(&self.tail).skip(all.saturating_sub(max)).copied().collect();
        let whole = if all > max || self.dropped > 0 {
            last.iter().position(|b| *b == b'\n').map_or(0, |at| at + 1)
        } else {
            0
        };
        String::from_utf8_lossy(&last[whole..]).into_owned()
    }

    /// The text with a line about how it ended.
    pub fn ended(&self, how: &str) -> String {
        let text = self.text();
        let gap = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
        format!("{text}{gap}[{how}]\n")
    }

    pub fn text(&self) -> String {
        let tail: Vec<u8> = self.tail.iter().copied().collect();
        if self.dropped == 0 {
            return String::from_utf8_lossy(&[&self.head[..], &tail].concat()).into_owned();
        }
        format!(
            "{}\n[{} bytes left out]\n{}",
            String::from_utf8_lossy(&self.head),
            self.dropped,
            String::from_utf8_lossy(&tail)
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_both_ends_of_long_output() {
        let mut b = Bounded::new(8);
        b.push(b"ab");
        b.push(b"cdef");
        assert_eq!(b.text(), "abcdef");
        b.push(b"ghijkl");
        assert_eq!(b.text(), "abcd\n[4 bytes left out]\nijkl");
        assert_eq!((b.len(), b.end(8).as_str()), (12, "ijkl"));
    }

    #[test]
    fn the_end_has_whole_lines() {
        let mut b = Bounded::new(12);
        b.push("one\nzwö\n3".as_bytes());
        assert_eq!((b.end(100), b.end(7)), ("one\nzwö\n3".into(), "zwö\n3".into()));
        assert_eq!(b.ended("exit 0"), "one\nzwö\n3\n[exit 0]\n");
    }
}
