//! anthropic's /v1/messages.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::header::{HeaderValue, RETRY_AFTER};
use reqwest::{Client, Response, StatusCode, Url};
use serde_json::{Value, json};

use crate::engagement::{Effort, Model, ProviderKind};
use crate::message::{Call, Message, Native};
use crate::provider::{CUT, Delta, Lines, Reply};

const VERSION: &str = "2026-10-21";
/// Allows `block_binding` in the request.
const BETA: &str = "thinking-binding-controls-2026-08-01";
const MAX_OUTPUT: usize = 64_000;
const ATTEMPTS: u32 = 4;

pub struct Anthropic {
    client: Client,
    url: Url,
    key: HeaderValue,
    model: String,
    context: usize,
    effort: Option<Effort>,
}

impl Anthropic {
    pub fn new(client: Client, model: &Model) -> Result<Self> {
        let name = &model.key_env;
        let key = std::env::var(name).with_context(|| format!("cannot read the api key from ${name}"))?;
        let mut key = HeaderValue::from_str(key.trim()).with_context(|| format!("${name} is not an api key"))?;
        key.set_sensitive(true);
        let url = model.url.join("/v1/messages")?;
        Ok(Self { client, url, key, model: model.name.clone(), context: model.context, effort: model.effort })
    }

    fn max_output(&self) -> usize {
        MAX_OUTPUT.min(self.context / 4)
    }

    pub fn budget(&self) -> usize {
        self.context - self.max_output()
    }

    pub fn body(&self, history: &[Message], tools: &Value) -> Value {
        let mut system = Vec::new();
        let mut messages: Vec<Value> = Vec::new();
        // Results of one reply have to share a message, so blocks of the same role are joined.
        let mut push = |role: &str, blocks: Vec<Value>| match messages.last_mut() {
            _ if blocks.is_empty() => {}
            Some(last) if last["role"] == role => {
                last["content"].as_array_mut().into_iter().for_each(|c| c.extend(blocks.iter().cloned()));
            }
            _ => messages.push(json!({"role": role, "content": blocks})),
        };
        for message in history {
            match message {
                // Cached apart from the conversation, so that other sessions can use it with the tools before it.
                Message::System { content } => {
                    system.push(json!({"type": "text", "text": content, "cache_control": {"type": "ephemeral"}}));
                }
                Message::User { content } => push("user", vec![json!({"type": "text", "text": content})]),
                Message::Assistant { native: Some(Native { provider: ProviderKind::Anthropic, data }), .. } => {
                    push("assistant", data.as_array().cloned().unwrap_or_default());
                }
                Message::Assistant { content, calls, .. } => {
                    let text = (!content.is_empty()).then(|| json!({"type": "text", "text": content}));
                    let calls =
                        calls.iter().map(|c| json!({"type": "tool_use", "id": c.id, "name": c.name, "input": c.args}));
                    push("assistant", text.into_iter().chain(calls).collect());
                }
                Message::Tool { call, content, failed } => push(
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": call.id,
                        "content": content,
                        "is_error": failed,
                    })],
                ),
            }
        }
        let tools: Vec<Value> = tools
            .as_array()
            .into_iter()
            .flatten()
            .map(|t| &t["function"])
            .map(|f| json!({"name": f["name"], "description": f["description"], "input_schema": f["parameters"]}))
            .collect();
        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_output(),
            "stream": true,
            "system": system,
            "tools": tools,
            "messages": messages,
            // Caches up to the last block, so that the next step only pays in full for what is new.
            "cache_control": {"type": "ephemeral"},
            // Thinking is only valid after the exact conversation that led to it. That changes when a summary replaces its
            // start, or when a session is resumed with other tools; the model then goes on without that thinking.
            "thinking": {
                "type": "adaptive",
                "display": "summarized",
                "block_binding": {"prefix_mismatch_behavior": "drop_block"},
            },
        });
        if let Some(effort) = self.effort {
            body["output_config"] = json!({"effort": effort});
        }
        body
    }

    pub async fn send(&self, body: &Value, mut on_delta: impl FnMut(Delta)) -> Result<Reply> {
        let mut lines = Lines::new(self.post(body, &mut on_delta).await?);
        let mut stream = Stream::default();
        while let Some(line) = lines.next().await? {
            // The other lines repeat the event's type.
            let Some(data) = line.strip_prefix(b"data:") else { continue };
            let event = serde_json::from_slice(data).context("unexpected response")?;
            if stream.event(event, &mut on_delta)? {
                return stream.finish();
            }
        }
        bail!("the response ended early")
    }

    /// Tries again when the api is busy, which it says before it sends any of the answer.
    async fn post(&self, body: &Value, on_delta: &mut impl FnMut(Delta)) -> Result<Response> {
        let mut attempt = 1;
        loop {
            let request = self
                .client
                .post(self.url.clone())
                .header("x-api-key", self.key.clone())
                .header("anthropic-version", VERSION)
                .header("anthropic-beta", BETA)
                .json(body);
            let response = request.send().await.context("request failed")?;
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            let after = response.headers().get(RETRY_AFTER).and_then(|v| v.to_str().ok()?.parse().ok());
            let wait = after.unwrap_or(2u64.pow(attempt));
            let text = response.text().await.unwrap_or_default();
            let error = serde_json::from_str(&text).map_or(text, |e: Value| describe(&e["error"]));
            let busy = status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error();
            if !busy || attempt == ATTEMPTS || wait > 60 {
                bail!("{status}: {}", error.trim());
            }
            on_delta(Delta::Notice(format!("{status}: {}; trying again in {wait}s", error.trim())));
            tokio::time::sleep(Duration::from_secs(wait)).await;
            attempt += 1;
        }
    }
}

fn describe(error: &Value) -> String {
    match (error["type"].as_str(), error["message"].as_str()) {
        (Some(kind), Some(message)) => format!("{message} ({kind})"),
        _ => error.to_string(),
    }
}

fn append(value: &mut Value, more: &str) {
    if let Value::String(text) = value {
        text.push_str(more);
    } else {
        *value = more.into();
    }
}

/// A response so far.
#[derive(Default)]
struct Stream {
    /// Content blocks as the api wants them back.
    blocks: Vec<Value>,
    /// The input of the current call, which arrives as pieces of json.
    input: String,
    stop: Value,
    reply: Reply,
}

impl Stream {
    /// Returns whether the response is complete. Unknown events are skipped, since the api may add some.
    fn event(&mut self, event: Value, on_delta: &mut impl FnMut(Delta)) -> Result<bool> {
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                let message = &event["message"];
                let count = |field: &str| message["usage"][field].as_u64().unwrap_or(0) as usize;
                self.reply.cached_tokens = count("cache_read_input_tokens");
                self.reply.prompt_tokens =
                    count("input_tokens") + count("cache_creation_input_tokens") + self.reply.cached_tokens;
                let changes = message["input_transformations"].as_array().into_iter().flatten();
                self.reply.forgotten = changes.filter(|c| c["type"] == "thinking_dropped").count();
            }
            "content_block_start" => {
                self.input.clear();
                self.blocks.push(event["content_block"].clone());
            }
            "content_block_delta" => {
                let delta = &event["delta"];
                let block = self.blocks.last_mut().context("unexpected response")?;
                let part = |field: &str| delta[field].as_str().unwrap_or_default();
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        append(&mut block["text"], part("text"));
                        self.reply.content.push_str(part("text"));
                        on_delta(Delta::Text(part("text")));
                    }
                    "thinking_delta" => {
                        append(&mut block["thinking"], part("thinking"));
                        self.reply.thinking.push_str(part("thinking"));
                        on_delta(Delta::Thinking(part("thinking")));
                    }
                    "signature_delta" => append(&mut block["signature"], part("signature")),
                    "input_json_delta" => self.input.push_str(part("partial_json")),
                    _ => {}
                }
            }
            "content_block_stop" => {
                let block = self.blocks.last_mut().context("unexpected response")?;
                if block["type"] == "tool_use" && !self.input.is_empty() {
                    // Null if it is incomplete. That is an error only if the call is to run.
                    block["input"] = serde_json::from_str(&self.input).unwrap_or_default();
                }
                // Blocks arrive one after the other, and the next one should not run into this one.
                if block["type"] == "thinking" && block["thinking"].as_str().is_some_and(|t| !t.is_empty()) {
                    self.reply.thinking.push('\n');
                    on_delta(Delta::Thinking("\n"));
                }
            }
            "message_delta" => {
                self.stop = event["delta"]["stop_reason"].clone();
                self.reply.output_tokens = event["usage"]["output_tokens"].as_u64().unwrap_or(0) as usize;
                if self.stop == "refusal" {
                    let details = &event["delta"]["stop_details"];
                    let why = [&details["category"], &details["explanation"]].map(|v| v.as_str().unwrap_or_default());
                    bail!("the model declined to answer: {}", why.join(" ").trim());
                }
            }
            "message_stop" => return Ok(true),
            "error" => bail!("{}", describe(&event["error"])),
            _ => {}
        }
        Ok(false)
    }

    fn finish(mut self) -> Result<Reply> {
        let calls = match self.stop.as_str().unwrap_or_default() {
            "tool_use" => true,
            "end_turn" | "stop_sequence" => false,
            "max_tokens" | "model_context_window_exceeded" => {
                self.reply.notes.push(CUT.into());
                false
            }
            other => bail!("the model stopped for an unknown reason: {other}"),
        };
        // The api does not take these back: calls that get no result, thinking that was cut off, and empty text.
        self.blocks.retain(|b| match b["type"].as_str().unwrap_or_default() {
            "tool_use" => calls,
            "thinking" => b["signature"].as_str().is_some_and(|s| !s.is_empty()),
            "text" => b["text"].as_str().is_some_and(|t| !t.is_empty()),
            _ => true,
        });
        for block in self.blocks.iter().filter(|b| b["type"] == "tool_use") {
            let (Some(id), Some(name), true) =
                (block["id"].as_str(), block["name"].as_str(), block["input"].is_object())
            else {
                bail!("the model made a call that cannot be read: {block}");
            };
            self.reply.calls.push(Call { id: id.into(), name: name.into(), args: block["input"].clone() });
        }
        self.reply.native = Some(Native { provider: ProviderKind::Anthropic, data: self.blocks.into() });
        Ok(self.reply)
    }
}
