//! Talks to any OpenAI-compatible chat server (llama.cpp or Ollama).

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tools;

#[derive(Debug, Clone)]
pub enum Message {
    System(String),
    User(String),
    Assistant { text: String, calls: Vec<RawCall> },
    ToolResult { call_id: String, text: String },
}

/// A tool call exactly as the model wrote it: untrusted until parsed.
#[derive(Debug, Clone, PartialEq)]
pub struct RawCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Default)]
pub struct Reply {
    pub text: String,
    pub calls: Vec<RawCall>,
}

/// Tests swap in a fake one of these. (The lint warns that callers can't
/// require the future to be `Send`; we run on one task, so we never need to.)
#[allow(async_fn_in_trait)]
pub trait Model {
    async fn chat(&self, messages: &[Message], use_tools: bool) -> Result<Reply>;
}

pub struct OpenAiModel {
    http: reqwest::Client,
    url: String,
    name: String,
}

impl OpenAiModel {
    pub fn new(base_url: &str, name: &str, timeout: Duration) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(timeout)
                .connect_timeout(Duration::from_secs(3))
                .build()?,
            url: format!("{}/chat/completions", base_url.trim_end_matches('/')),
            name: name.to_owned(),
        })
    }
}

impl Model for OpenAiModel {
    async fn chat(&self, messages: &[Message], use_tools: bool) -> Result<Reply> {
        let body = json!({
            "model": self.name,
            "messages": messages.iter().map(to_json).collect::<Vec<_>>(),
            // Precise for tool calls, looser for jokes.
            "temperature": if use_tools { 0.2 } else { 0.8 },
            "max_tokens": if use_tools { 400 } else { 120 },
            // Turn "thinking" off: the first is for llama.cpp, the second for Ollama.
            "chat_template_kwargs": { "enable_thinking": false },
            "reasoning_effort": "none",
            // The tools are sent even when unused, so that every request starts
            // with the same text and the server can reuse its cached work.
            "tools": tools::definitions(),
            // Small models like to chat about an action instead of taking it.
            // Making them always pick a tool (one of which is "reply") stops
            // that. Servers that don't support this ignore it.
            "tool_choice": if use_tools { "required" } else { "none" },
        });
        let response = self
            .http
            .post(&self.url)
            .json(&body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("could not reach the model server")?;
        let status = response.status();
        if !status.is_success() {
            // The body could echo the chat, so only the status is reported.
            bail!("the model server answered with {status}");
        }
        let parsed: Completion = response
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .context("the model server sent an unexpected reply")?;
        let message = parsed.choices.into_iter().next().context("the model server sent no choices")?.message;
        Ok(Reply {
            text: strip_thinking(&message.content.unwrap_or_default()),
            calls: message
                .tool_calls
                .unwrap_or_default()
                .into_iter()
                .enumerate()
                .map(|(i, call)| RawCall {
                    id: call.id.unwrap_or_else(|| format!("call_{i}")),
                    name: call.function.name,
                    arguments: match call.function.arguments {
                        Value::String(text) => text,
                        other => other.to_string(),
                    },
                })
                .collect(),
        })
    }
}

fn to_json(message: &Message) -> Value {
    match message {
        Message::System(text) => json!({ "role": "system", "content": text }),
        Message::User(text) => json!({ "role": "user", "content": text }),
        Message::Assistant { text, calls } if calls.is_empty() => {
            json!({ "role": "assistant", "content": text })
        }
        Message::Assistant { text, calls } => json!({
            "role": "assistant",
            "content": text,
            "tool_calls": calls.iter().map(|c| json!({
                "id": c.id,
                "type": "function",
                "function": { "name": c.name, "arguments": c.arguments },
            })).collect::<Vec<_>>(),
        }),
        Message::ToolResult { call_id, text } => {
            json!({ "role": "tool", "tool_call_id": call_id, "content": text })
        }
    }
}

/// Some servers leave the model's private reasoning in the reply.
fn strip_thinking(text: &str) -> String {
    text.rsplit("</think>").next().unwrap_or(text).trim().to_owned()
}

#[derive(Deserialize)]
struct Completion {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: ReplyMessage,
}

#[derive(Deserialize)]
struct ReplyMessage {
    content: Option<String>,
    tool_calls: Option<Vec<WireCall>>,
}

#[derive(Deserialize)]
struct WireCall {
    id: Option<String>,
    function: WireFunction,
}

#[derive(Deserialize)]
struct WireFunction {
    name: String,
    #[serde(default)]
    arguments: Value,
}
