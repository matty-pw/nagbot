//! The chat app, reduced to what the bot needs. To add iMessage, implement
//! this trait and change one line in `main.rs`.

use anyhow::Result;
use jiff::Timestamp;

#[derive(Debug, Clone)]
pub struct Incoming {
    /// `None` for photos, stickers and other things we can't read.
    pub text: Option<String>,
    pub sent_at: Timestamp,
}

#[allow(async_fn_in_trait)] // see `llm::Model`
pub trait Messenger {
    /// Waits for new messages. Must only return ones from the owner.
    async fn receive(&self) -> Result<Vec<Incoming>>;
    /// Sends to the owner. `Ok` means the service accepted the message.
    async fn send(&self, text: &str) -> Result<()>;
}
