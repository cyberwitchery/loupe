//! Rebuilds a session from its log: the history for the model, and the events for the interface.

use std::collections::VecDeque;

use anyhow::{Result, bail, ensure};

use crate::agent::{Event, STOPPED, stopped};
use crate::log::{Entry, Line, Setup};
use crate::message::{self, Call, Message};

/// The model may change between sessions. The target may not, because the history is about it.
pub fn check(past: &[Entry], now: &Setup) -> Result<()> {
    let Some(Entry::Session(then)) = past.first() else { bail!("the log does not start with a session") };
    ensure!(
        then.engagement == now.engagement && then.target == now.target,
        "the session belongs to {} at {}, not to {} at {}",
        then.engagement,
        then.target.display(),
        now.engagement,
        now.target.display()
    );
    Ok(())
}

/// The calls among `later` that may have changed something outside of the session, and those that an earlier branch
/// had already left behind.
pub fn left_behind(later: &[Line], writes: impl Fn(&str) -> bool) -> Vec<String> {
    let mut found = Vec::new();
    for line in later {
        match &line.entry {
            Entry::Branch(branch) => found.extend(branch.left_behind.iter().cloned()),
            Entry::Tool { call, output, failed } if writes(&call.name) && (!failed || output == STOPPED) => {
                found.push(call.summary());
            }
            _ => {}
        }
    }
    found
}

/// Returns the messages that summaries replaced, those that are left, and the events.
pub fn replay(past: &[Entry]) -> (Vec<Message>, Vec<Message>, Vec<Event>) {
    let mut replay = Replay::default();
    for (at, entry) in past.iter().enumerate() {
        replay.add(at, entry.clone());
    }
    replay.settle(past.len());
    (replay.replaced, replay.history, replay.events)
}

#[derive(Default)]
struct Replay {
    replaced: Vec<Message>,
    history: Vec<Message>,
    events: Vec<Event>,
    /// Calls of the last reply that have no result yet.
    open: VecDeque<Call>,
}

impl Replay {
    fn add(&mut self, at: usize, entry: Entry) {
        match entry {
            Entry::Session(_) | Entry::Request(_) | Entry::Answer { .. } | Entry::Aside { .. } => {}
            Entry::Resume(_) => {
                self.settle(at);
                self.events.push(Event::Notice("resumed".into()));
            }
            Entry::Branch(branch) => {
                self.settle(at);
                self.events.push(Event::Notice(format!("branched from {}", branch.from)));
                if !branch.left_behind.is_empty() {
                    self.events.push(Event::Notice(format!(
                        "these calls came later there. they are not undone, and the model does not know of them:\n{}",
                        branch.left_behind.join("\n")
                    )));
                }
            }
            Entry::User(text) => {
                self.settle(at);
                self.events.push(Event::User { text: text.clone(), at });
                self.history.push(Message::User { content: text });
            }
            Entry::Reply { message, notes, prompt_tokens, output_tokens, .. } => {
                self.settle(at);
                if let Message::Assistant { thinking, content, calls, .. } = &message {
                    self.text(Event::Thinking, thinking);
                    self.text(Event::Text, content);
                    self.open = calls.clone().into();
                }
                self.events.push(Event::Usage { prompt: prompt_tokens, output: output_tokens });
                self.events.extend(notes.into_iter().map(Event::Notice));
                self.history.push(message);
            }
            Entry::Tool { call, output, failed } => {
                self.open.pop_front();
                self.result(call, output, failed);
                if self.open.is_empty() {
                    self.events.push(Event::ToolsDone { at: at + 1 });
                }
            }
            Entry::Summary { text, keep, .. } => {
                self.replaced.extend(message::compact(&mut self.history, keep, &text));
                self.events.push(Event::Summary(text));
            }
            Entry::Partial(text) => self.text(Event::Text, &text),
            Entry::Stopped(partial) => {
                self.text(Event::Text, &partial);
                self.events.push(stopped(&partial));
            }
            Entry::Error(text) => self.events.push(Event::Error(text)),
        }
    }

    fn text(&mut self, event: fn(String) -> Event, text: &str) {
        if !text.is_empty() {
            self.events.push(event(text.into()));
        }
    }

    fn result(&mut self, call: Call, content: String, failed: bool) {
        self.events.push(Event::ToolStart(call.clone()));
        self.events.push(Event::ToolEnd { output: content.clone(), failed });
        self.history.push(Message::Tool { call, content, failed });
    }

    /// loupe may have ended while tools ran. Providers want a result for every call, so those get one now.
    fn settle(&mut self, at: usize) {
        if self.open.is_empty() {
            return;
        }
        for call in std::mem::take(&mut self.open) {
            self.result(call, "error: loupe ended before this call finished".into(), true);
        }
        self.events.push(Event::ToolsDone { at });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn writes_are_left_behind_across_branches() {
        let tool = |name: &str, output: &str, failed| json!({"kind": "tool", "data": {"call": {"name": name, "args": {}}, "output": output, "failed": failed}});
        let setup =
            json!({"engagement": "a", "target": "/t", "url": "u", "model": "m", "exec_image": null, "loupe": "0"});
        let later: Vec<Line> = [
            json!({"kind": "branch", "data": {"from": "x", "entries": 1, "left_behind": ["earlier"], "setup": setup}}),
            tool("read", "x", false),
            tool("add", "ok", false),
            tool("add", "error: refused", true),
            tool("attach", STOPPED, true),
        ]
        .into_iter()
        .map(|mut line| {
            line["ms"] = json!(1);
            serde_json::from_value(line).unwrap()
        })
        .collect();
        assert_eq!(left_behind(&later, |t| t != "read"), ["earlier", "add", "attach"]);
    }
}
