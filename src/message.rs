//! The conversation as loupe keeps it, independent of any provider's wire format.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engagement::ProviderKind;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Call {
    /// Unique within the history. A result refers to its call by this.
    #[serde(default)]
    pub id: String,
    pub name: String,
    pub args: Value,
}

impl Call {
    /// The call on one line, for the transcript.
    pub fn summary(&self) -> String {
        let mut out = self.name.clone();
        for (key, value) in self.args() {
            out.push_str(&format!(" {key}={value}"));
        }
        out
    }

    /// The names of the arguments and their values as text.
    pub fn args(&self) -> impl Iterator<Item = (&str, String)> {
        let args = self.args.as_object().into_iter().flatten();
        args.map(|(key, value)| (key.as_str(), value.as_str().map_or_else(|| value.to_string(), str::to_owned)))
    }
}

/// A reply in the provider's own format, for what the other fields cannot hold, such as signed thinking. That provider
/// gets it back unchanged; to any other it means nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Native {
    pub provider: ProviderKind,
    pub data: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum Message {
    System {
        content: String,
    },
    User {
        content: String,
    },
    Assistant {
        thinking: String,
        content: String,
        calls: Vec<Call>,
        #[serde(default)]
        native: Option<Native>,
    },
    Tool {
        call: Call,
        content: String,
        failed: bool,
    },
}

impl Message {
    /// A call and what it returned.
    pub fn result(&self) -> Option<(Call, String)> {
        match self {
            Self::Tool { call, content, .. } => Some((call.clone(), content.clone())),
            _ => None,
        }
    }

    /// Token estimate. Three bytes per token overestimates for code and english, which is the safe direction:
    /// ollama truncates an oversized prompt without an error.
    fn estimate(&self) -> usize {
        let bytes = match self {
            Self::System { content } | Self::User { content } => content.len(),
            Self::Assistant { native: Some(native), .. } => native.data.to_string().len(),
            Self::Assistant { thinking, content, calls, .. } => {
                thinking.len()
                    + content.len()
                    + calls.iter().map(|c| c.name.len() + c.args.to_string().len()).sum::<usize>()
            }
            Self::Tool { content, .. } => content.len(),
        };
        bytes / 3 + 16
    }
}

pub fn estimate(history: &[Message]) -> usize {
    history.iter().map(Message::estimate).sum()
}

/// How many messages at the end a summary leaves alone: the last reply with its results, or the new question.
pub fn newest(history: &[Message]) -> usize {
    let after = history.iter().rposition(|m| matches!(m, Message::Assistant { .. })).map_or(0, |at| at + 1);
    let worked = history[after..].iter().any(|m| matches!(m, Message::Tool { .. }));
    history.len() - after + usize::from(worked)
}

/// Puts the summary in the place of all but the last `keep` messages, and returns those it replaced. The system prompt
/// stays.
pub fn compact(history: &mut Vec<Message>, keep: usize, summary: &str) -> Vec<Message> {
    let start = usize::from(matches!(history.first(), Some(Message::System { .. })));
    let end = history.len().saturating_sub(keep).max(start);
    let content = format!("Summary of our conversation so far, which it replaces:\n\n{summary}");
    history.splice(start..end, [Message::User { content }]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_replaces_all_but_the_last_step() {
        let user = |t: &str| Message::User { content: t.into() };
        let reply = |t: &str| Message::Assistant {
            thinking: String::new(),
            content: t.into(),
            calls: Vec::new(),
            native: None,
        };
        let tool = || {
            let call = Call { id: "1".into(), name: "read".into(), args: Value::Null };
            Message::Tool { call, content: "x".into(), failed: false }
        };
        let mut h = vec![Message::System { content: "s".into() }, user("q"), reply("a"), tool(), reply("b"), tool()];
        let last = h[4..].to_vec();
        assert_eq!(newest(&h), 2);
        assert_eq!(compact(&mut h, 2, "all fine").len(), 3);
        assert!(matches!(&h[1], Message::User { content } if content.contains("all fine")));
        assert_eq!(h[2..], last);
        // A new question stays, and the answer before it does not.
        assert_eq!(newest(&[user("q"), reply("a"), user("next")]), 1);
        assert_eq!(newest(&[user("q"), reply("a"), tool(), user("next")]), 3);
    }
}
