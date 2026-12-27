//! How annoyed the bot is. Code keeps the score; the model only acts it out.

use anyhow::Result;
use jiff::{SignedDuration, Timestamp};

use crate::store::Store;
use crate::words::Excuse;

const MAX: i64 = 4;
/// Without new excuses, it cools down one level in this time.
const COOLS_EVERY: SignedDuration = SignedDuration::from_hours(6);

pub fn level(store: &Store, now: Timestamp) -> Result<i64> {
    let number = |key| -> Result<i64> { Ok(store.setting(key)?.and_then(|v| v.parse().ok()).unwrap_or(0)) };
    let elapsed = now.as_second() - number("mood_at")?;
    let cooled = elapsed.max(0) / COOLS_EVERY.as_secs();
    Ok((number("mood")? - cooled).clamp(0, MAX))
}

fn shift(store: &Store, now: Timestamp, by: i64) -> Result<()> {
    let new = (level(store, now)? + by).clamp(0, MAX);
    store.set_setting("mood", &new.to_string())?;
    store.set_setting("mood_at", &now.as_second().to_string())
}

pub fn heard_excuse(store: &Store, now: Timestamp, excuse: Excuse) -> Result<()> {
    match excuse {
        Excuse::Lazy => shift(store, now, 1),
        Excuse::Busy => Ok(()),
    }
}

pub fn heard_done(store: &Store, now: Timestamp) -> Result<()> {
    shift(store, now, -1)
}

/// Gentle mode: no act and no nagging, until the user asks for it back.
pub fn is_gentle(store: &Store) -> Result<bool> {
    Ok(store.setting("gentle")?.as_deref() == Some("1"))
}

pub fn set_gentle(store: &Store, on: bool) -> Result<()> {
    if on {
        store.stop_all_nags()?;
        store.set_setting("mood", "0")?;
    }
    store.set_setting("gentle", if on { "1" } else { "0" })
}

pub fn describe(level: i64) -> &'static str {
    match level {
        0 => "cheerful, dry and slightly cheeky",
        1 => "miffed. Raise an eyebrow at them. Don't encourage or praise",
        2 => "properly annoyed. Be sarcastic about their excuses. No encouragement, no pep talk",
        3 => {
            "very annoyed. Be blunt and exasperated, and point out how many excuses you've heard. No encouragement"
        }
        _ => "completely fed up. Theatrical outrage at yet another excuse. No encouragement at all",
    }
}
