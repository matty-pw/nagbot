//! A minimal Telegram client: long polling and plain-text messages.
//!
//! Telegram puts the bot token in every URL, and HTTP errors quote the URL.
//! So every error here has its URL removed before it goes anywhere.

use std::cell::Cell;
use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::messenger::{Incoming, Messenger};

const POLL_SECS: u64 = 50;
/// Telegram's limit is 4096 characters.
const MAX_MESSAGE: usize = 4000;

/// Prints as "[hidden]", so logging it by accident is harmless.
#[derive(Clone)]
pub struct Token(String);

impl Token {
    pub fn new(token: String) -> Self {
        Self(token)
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[hidden]")
    }
}

pub struct Telegram {
    http: reqwest::Client,
    server: String,
    token: Token,
    owner: i64,
    next_update: Cell<i64>,
}

impl Telegram {
    pub fn new(token: Token, owner: i64) -> Result<Self> {
        Self::with_server("https://api.telegram.org", token, owner)
    }

    /// Tests point this at a fake server.
    pub fn with_server(server: &str, token: Token, owner: i64) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(POLL_SECS + 15))
                .connect_timeout(Duration::from_secs(10))
                .build()?,
            server: server.to_owned(),
            token,
            owner,
            next_update: Cell::new(0),
        })
    }

    async fn call<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T> {
        let url = format!("{}/bot{}/{method}", self.server, self.token.0);
        let response = self
            .http
            .post(url)
            .json(&body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Telegram {method} failed"))?;
        let status = response.status();
        let answer: Answer<T> = response
            .json()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("Telegram {method} answered with {status}"))?;
        match answer.result {
            Some(result) if answer.ok => Ok(result),
            _ => {
                let why = answer.description.unwrap_or_default();
                bail!("Telegram {method}: {}", why.replace(&self.token.0, "[hidden]"))
            }
        }
    }

    async fn updates(&self, wait: u64) -> Result<Vec<Update>> {
        let body = json!({
            "offset": self.next_update.get(),
            "timeout": wait,
            "allowed_updates": ["message"],
        });
        self.call("getUpdates", body).await
    }

    /// Waits for anyone to message the bot and returns their chat ID. Only
    /// used by the one-off `nagbot chat-id` setup command.
    pub async fn wait_for_chat_id(&self) -> Result<i64> {
        loop {
            if let Some(m) = self.updates(POLL_SECS).await?.into_iter().find_map(|u| u.message) {
                return Ok(m.chat.id);
            }
        }
    }

    fn accept(&self, message: TgMessage) -> Option<Incoming> {
        // Both must match, so being added to a group doesn't let others in.
        let from_owner = message.from.is_some_and(|user| user.id == self.owner);
        if message.chat.id != self.owner || !from_owner {
            tracing::debug!("ignored a message from someone else");
            return None;
        }
        Some(Incoming { text: message.text, sent_at: Timestamp::from_second(message.date).ok()? })
    }
}

impl Messenger for Telegram {
    async fn receive(&self) -> Result<Vec<Incoming>> {
        let updates = self.updates(POLL_SECS).await?;
        let Some(last) = updates.iter().map(|u| u.update_id).max() else {
            return Ok(Vec::new());
        };
        self.next_update.set(last + 1);
        // Tell Telegram we have these before acting on them. Otherwise a crash
        // would replay them and could create the same reminder twice.
        if let Err(error) = self.updates(0).await {
            tracing::warn!("could not acknowledge messages: {error:#}");
        }
        Ok(updates.into_iter().filter_map(|u| self.accept(u.message?)).collect())
    }

    async fn send(&self, text: &str) -> Result<()> {
        for part in split(text) {
            let body = json!({ "chat_id": self.owner, "text": part });
            let _: Value = self.call("sendMessage", body).await?;
        }
        Ok(())
    }
}

/// Splits long messages, at line breaks where possible.
fn split(text: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    for line in text.split_inclusive('\n') {
        for piece in line.chars().collect::<Vec<_>>().chunks(MAX_MESSAGE) {
            let current = parts.last().map_or(0, |p| p.chars().count());
            if current + piece.len() > MAX_MESSAGE {
                parts.push(String::new());
            }
            if let Some(last) = parts.last_mut() {
                last.extend(piece);
            }
        }
    }
    parts
}

#[derive(Deserialize)]
struct Answer<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Deserialize)]
struct Update {
    update_id: i64,
    message: Option<TgMessage>,
}

#[derive(Deserialize)]
struct TgMessage {
    chat: Chat,
    from: Option<User>,
    date: i64,
    text: Option<String>,
}

#[derive(Deserialize)]
struct Chat {
    id: i64,
}

#[derive(Deserialize)]
struct User {
    id: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_messages_are_split_without_losing_text() {
        let text = "a line of reminders\n".repeat(500);
        let parts = split(&text);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.chars().count() <= MAX_MESSAGE));
        assert_eq!(parts.concat(), text);
    }
}
