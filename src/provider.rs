//! What every provider has in common. A provider turns the history into a request, and a response into a reply.

use std::time::Duration;

use anyhow::{Context, Result};
use reqwest::{Client, Response, redirect};
use serde_json::Value;

use crate::anthropic::Anthropic;
use crate::engagement::{Model, ProviderKind};
use crate::message::{Call, Message, Native};
use crate::ollama::Ollama;

pub const CUT: &str = "the answer hit the output limit and is cut off";

pub enum Delta<'a> {
    Thinking(&'a str),
    Text(&'a str),
    /// Something the analyst should know while the request runs.
    Notice(String),
}

#[derive(Debug, Default)]
pub struct Reply {
    pub thinking: String,
    pub content: String,
    pub calls: Vec<Call>,
    pub native: Option<Native>,
    pub prompt_tokens: usize,
    /// How many of the prompt's tokens the provider had cached.
    pub cached_tokens: usize,
    pub output_tokens: usize,
    /// How many earlier thoughts the provider kept from the model.
    pub forgotten: usize,
    /// What is unusual about this reply.
    pub notes: Vec<String>,
}

pub enum Provider {
    Ollama(Ollama),
    Anthropic(Anthropic),
}

impl Provider {
    pub fn new(model: &Model) -> Result<Self> {
        // A redirect or a proxy would carry target content to a host the engagement does not allow.
        let client = Client::builder()
            .user_agent("loupe")
            .redirect(redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        Ok(match model.provider {
            ProviderKind::Ollama => Self::Ollama(Ollama::new(client, model)?),
            ProviderKind::Anthropic => Self::Anthropic(Anthropic::new(client, model)?),
        })
    }

    /// Tokens the prompt may use.
    pub fn budget(&self) -> usize {
        match self {
            Self::Ollama(p) => p.budget(),
            Self::Anthropic(p) => p.budget(),
        }
    }

    pub fn body(&self, history: &[Message], tools: &Value) -> Value {
        match self {
            Self::Ollama(p) => p.body(history, tools),
            Self::Anthropic(p) => p.body(history, tools),
        }
    }

    /// A request that can only be answered in words, for a summary.
    pub fn wordy(&self, history: &[Message], tools: &Value) -> Value {
        match self {
            Self::Ollama(p) => p.body(history, &Value::Array(Vec::new())),
            // The api wants the tools that earlier calls used.
            Self::Anthropic(p) => {
                let mut body = p.body(history, tools);
                body["tool_choice"] = serde_json::json!({"type": "none"});
                body
            }
        }
    }

    /// Sends one request. Dropping the future closes the connection, which is how a turn is stopped.
    pub async fn send(&self, body: &Value, on_delta: impl FnMut(Delta)) -> Result<Reply> {
        match self {
            Self::Ollama(p) => p.send(body, on_delta).await,
            Self::Anthropic(p) => p.send(body, on_delta).await,
        }
    }
}

/// A response body, line by line.
pub struct Lines {
    response: Response,
    buffer: Vec<u8>,
}

impl Lines {
    pub fn new(response: Response) -> Self {
        Self { response, buffer: Vec::new() }
    }

    /// The next line that is not empty. An unfinished last line is left out.
    pub async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.buffer.drain(..=end).collect();
                if !line.trim_ascii().is_empty() {
                    return Ok(Some(line.trim_ascii().to_vec()));
                }
            }
            match self.response.chunk().await.context("connection lost")? {
                Some(bytes) => self.buffer.extend_from_slice(&bytes),
                None => return Ok(None),
            }
        }
    }
}
