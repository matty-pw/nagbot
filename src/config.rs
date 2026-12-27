//! Settings, read from the environment or a `.env` file.

use std::env;
use std::time::Duration;

use anyhow::{Context, Result};
use jiff::tz::TimeZone;

use crate::telegram::Token;

pub struct Config {
    pub model_url: String,
    pub model_name: String,
    pub model_timeout: Duration,
    pub database: String,
    pub tz: TimeZone,
}

impl Config {
    pub fn load() -> Result<Self> {
        let seconds = optional("MODEL_TIMEOUT_SECS", "60");
        let zone = optional("TIMEZONE", "Europe/London");
        Ok(Self {
            model_url: optional("MODEL_URL", "http://127.0.0.1:8080/v1"),
            model_name: optional("MODEL_NAME", "qwen3.5-4b"),
            model_timeout: Duration::from_secs(
                seconds.parse().context("MODEL_TIMEOUT_SECS must be a number")?,
            ),
            database: optional("DATABASE_PATH", "nagbot.db"),
            tz: TimeZone::get(&zone).context("TIMEZONE is not a known time zone")?,
        })
    }
}

/// These errors name the setting but never repeat its value.
pub fn token() -> Result<Token> {
    Ok(Token::new(required("TELEGRAM_BOT_TOKEN")?))
}

pub fn owner() -> Result<i64> {
    required("TELEGRAM_CHAT_ID")?.parse().ok().context("TELEGRAM_CHAT_ID must be a number")
}

fn required(key: &str) -> Result<String> {
    env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty() && value != "replace-me")
        .with_context(|| format!("{key} is not set. Add it to .env"))
}

fn optional(key: &str, default: &str) -> String {
    env::var(key).ok().filter(|value| !value.is_empty()).unwrap_or_else(|| default.to_owned())
}
