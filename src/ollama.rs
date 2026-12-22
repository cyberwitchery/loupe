//! ollama's /api/chat.

use anyhow::{Context, Result, bail};
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::engagement::Model;
use crate::message::{Call, Message};
use crate::provider::{CUT, Delta, Lines, Reply};

pub struct Ollama {
    client: Client,
    url: Url,
    model: String,
    context: usize,
}

#[derive(Deserialize)]
struct Chunk {
    error: Option<String>,
    #[serde(default)]
    message: ChunkMessage,
    #[serde(default)]
    done: bool,
    done_reason: Option<String>,
    #[serde(default)]
    prompt_eval_count: usize,
    #[serde(default)]
    eval_count: usize,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ChunkMessage {
    content: String,
    thinking: String,
    tool_calls: Vec<ToolCall>,
}

#[derive(Deserialize)]
struct ToolCall {
    function: Function,
}

#[derive(Deserialize)]
struct Function {
    name: String,
    #[serde(default)]
    arguments: Value,
}

impl Ollama {
    pub fn new(client: Client, model: &Model) -> Result<Self> {
        let url = model.url.join("/api/chat")?;
        Ok(Self { client, url, model: model.name.clone(), context: model.context })
    }

    /// Tokens kept free for the answer.
    fn reserve(&self) -> usize {
        self.context / 4
    }

    pub fn budget(&self) -> usize {
        self.context - self.reserve()
    }

    pub fn body(&self, history: &[Message], tools: &Value) -> Value {
        let messages: Vec<Value> = history
            .iter()
            .map(|m| match m {
                Message::System { content } => json!({"role": "system", "content": content}),
                Message::User { content } => json!({"role": "user", "content": content}),
                Message::Assistant { thinking, content, calls, .. } => {
                    let calls: Vec<Value> =
                        calls.iter().map(|c| json!({"function": {"name": c.name, "arguments": c.args}})).collect();
                    json!({"role": "assistant", "thinking": thinking, "content": content, "tool_calls": calls})
                }
                Message::Tool { call, content, .. } => json!({
                    "role": "tool",
                    "tool_name": call.name,
                    "content": content,
                }),
            })
            .collect();
        json!({
            "model": self.model,
            "messages": messages,
            "tools": tools,
            "stream": true,
            "options": {"num_ctx": self.context, "num_predict": self.reserve()},
        })
    }

    pub async fn send(&self, body: &Value, mut on_delta: impl FnMut(Delta)) -> Result<Reply> {
        let response = self.client.post(self.url.clone()).json(body).send().await.context("request failed")?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            bail!("{status}: {}", text.trim());
        }
        let mut reply = Reply::default();
        let mut lines = Lines::new(response);
        while let Some(line) = lines.next().await? {
            let chunk: Chunk = serde_json::from_slice(&line).context("unexpected response")?;
            if let Some(error) = chunk.error {
                bail!("{error}");
            }
            if !chunk.message.thinking.is_empty() {
                on_delta(Delta::Thinking(&chunk.message.thinking));
                reply.thinking.push_str(&chunk.message.thinking);
            }
            if !chunk.message.content.is_empty() {
                on_delta(Delta::Text(&chunk.message.content));
                reply.content.push_str(&chunk.message.content);
            }
            let calls = chunk.message.tool_calls.into_iter().map(|c| c.function);
            reply.calls.extend(calls.map(|f| Call { id: String::new(), name: f.name, args: f.arguments }));
            if chunk.done {
                reply.prompt_tokens = chunk.prompt_eval_count;
                reply.output_tokens = chunk.eval_count;
                if chunk.done_reason.as_deref() == Some("length") {
                    reply.notes.push(CUT.into());
                }
                return Ok(reply);
            }
        }
        bail!("the response ended early")
    }
}
