//! SQLite storage. The database is the single source of truth: confirmations
//! are always built from a row read back from here.
//!
//! Undo works by keeping a copy of each row from before a change. Everything
//! done for one message shares a group number, so one undo reverts all of it.

use anyhow::{Context, Result};
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};

use crate::schedule::Repeat;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Reminder {
    /// 0 until saved.
    pub id: i64,
    pub text: String,
    pub repeat: Option<Repeat>,
    /// Next scheduled time. `None` once a one-off has been sent.
    pub next_at: Option<Timestamp>,
    /// An extra alert for the current occurrence, set by snoozing.
    pub snooze_at: Option<Timestamp>,
    /// Sent, but not yet marked done or skipped.
    pub waiting: bool,
    pub nag_at: Option<Timestamp>,
    pub nags_left: u8,
}

impl Reminder {
    /// Marks the current occurrence as dealt with.
    pub fn settle(&mut self) {
        self.waiting = false;
        self.snooze_at = None;
        self.nag_at = None;
        self.nags_left = 0;
    }

    /// When the user will next hear about this, ignoring nags.
    pub fn next_alert(&self) -> Option<Timestamp> {
        match (self.snooze_at, self.next_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

pub struct Store {
    db: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS reminders (
    id        INTEGER PRIMARY KEY AUTOINCREMENT, -- never reuses a number
    text      TEXT NOT NULL,
    repeat    TEXT,             -- JSON rule, NULL for one-offs
    next_at   INTEGER,          -- times are Unix seconds (UTC)
    snooze_at INTEGER,
    waiting   INTEGER NOT NULL,
    nag_at    INTEGER,
    nags_left INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS changes (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    grp         INTEGER NOT NULL,
    reminder_id INTEGER NOT NULL,
    before      TEXT              -- JSON row, NULL if it was newly created
);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";
const KEEP_UNDO_GROUPS: i64 = 50;

impl Store {
    pub fn open(path: &str) -> Result<Self> {
        let db = Connection::open(path).context("could not open the database")?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        Self::with(db)
    }

    pub fn in_memory() -> Result<Self> {
        Self::with(Connection::open_in_memory()?)
    }

    fn with(db: Connection) -> Result<Self> {
        db.execute_batch(SCHEMA)?;
        Ok(Self { db })
    }

    /// All reminders, soonest first; ones waiting for an answer come first.
    pub fn list(&self) -> Result<Vec<Reminder>> {
        let mut query = self.db.prepare("SELECT * FROM reminders ORDER BY id")?;
        let mut all = query
            .query_map([], from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        all.sort_by_key(|r| (!r.waiting, r.next_alert().is_none(), r.next_alert()));
        Ok(all)
    }

    pub fn get(&self, id: i64) -> Result<Option<Reminder>> {
        let mut query = self.db.prepare("SELECT * FROM reminders WHERE id = ?1")?;
        Ok(query.query_row([id], from_row).optional()?)
    }

    /// Starts a new undo group. Call once per incoming message.
    pub fn new_group(&self) -> Result<i64> {
        let last: i64 =
            self.db
                .query_row("SELECT COALESCE(MAX(grp), 0) FROM changes", [], |r| {
                    r.get(0)
                })?;
        Ok(last + 1)
    }

    pub fn create(&self, group: i64, new: &Reminder) -> Result<Reminder> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO reminders (text, waiting, nags_left) VALUES (?1, 0, 0)",
            [&new.text],
        )?;
        let id = tx.last_insert_rowid();
        write(&tx, &Reminder { id, ..new.clone() })?;
        log_change(&tx, group, id, None)?;
        tx.commit()?;
        self.get(id)?.context("the new reminder is missing")
    }

    /// Saves a change the user asked for, so it can be undone. Returns the row
    /// as it now is in the database.
    pub fn change(&self, group: i64, r: &Reminder) -> Result<Reminder> {
        let tx = self.db.unchecked_transaction()?;
        let before = self.get(r.id)?.context("no such reminder")?;
        log_change(&tx, group, r.id, Some(&before))?;
        write(&tx, r)?;
        tx.commit()?;
        self.get(r.id)?.context("the changed reminder is missing")
    }

    pub fn delete(&self, group: i64, id: i64) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        let before = self.get(id)?.context("no such reminder")?;
        log_change(&tx, group, id, Some(&before))?;
        tx.execute("DELETE FROM reminders WHERE id = ?1", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// Saves the scheduler's own bookkeeping, which isn't something to undo.
    pub fn save_quietly(&self, r: &Reminder) -> Result<()> {
        write(&self.db, r)
    }

    pub fn stop_all_nags(&self) -> Result<()> {
        self.db
            .execute("UPDATE reminders SET nag_at = NULL, nags_left = 0", [])?;
        Ok(())
    }

    /// Reverts the latest group. `fix` can adjust a restored row, since time
    /// has moved on since it was saved. Returns (id, row now) per reminder;
    /// no row means that undoing removed it.
    pub fn undo(&self, fix: impl Fn(&mut Reminder)) -> Result<Vec<(i64, Option<Reminder>)>> {
        let tx = self.db.unchecked_transaction()?;
        let changes: Vec<(i64, i64, Option<String>)> = tx
            .prepare(
                "SELECT id, reminder_id, before FROM changes
                 WHERE grp = (SELECT MAX(grp) FROM changes) ORDER BY id DESC",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;

        let mut touched = Vec::new();
        for (change_id, id, before) in changes {
            match before {
                None => {
                    tx.execute("DELETE FROM reminders WHERE id = ?1", [id])?;
                }
                Some(json) => {
                    let mut r: Reminder = serde_json::from_str(&json)?;
                    fix(&mut r);
                    write(&tx, &r)?;
                }
            }
            tx.execute("DELETE FROM changes WHERE id = ?1", [change_id])?;
            if !touched.contains(&id) {
                touched.push(id);
            }
        }
        tx.commit()?;
        touched
            .into_iter()
            .map(|id| Ok((id, self.get(id)?)))
            .collect()
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        let mut query = self
            .db
            .prepare("SELECT value FROM settings WHERE key = ?1")?;
        Ok(query.query_row([key], |r| r.get(0)).optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO settings VALUES (?1, ?2)
             ON CONFLICT (key) DO UPDATE SET value = excluded.value",
            [key, value],
        )?;
        Ok(())
    }
}

fn log_change(db: &Connection, group: i64, id: i64, before: Option<&Reminder>) -> Result<()> {
    let before = before.map(serde_json::to_string).transpose()?;
    db.execute(
        "INSERT INTO changes (grp, reminder_id, before) VALUES (?1, ?2, ?3)",
        params![group, id, before],
    )?;
    db.execute(
        "DELETE FROM changes WHERE grp <= ?1",
        [group - KEEP_UNDO_GROUPS],
    )?;
    Ok(())
}

fn write(db: &Connection, r: &Reminder) -> Result<()> {
    let seconds = |at: Option<Timestamp>| at.map(Timestamp::as_second);
    db.execute(
        "INSERT OR REPLACE INTO reminders
         (id, text, repeat, next_at, snooze_at, waiting, nag_at, nags_left)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            r.id,
            r.text,
            r.repeat.as_ref().map(serde_json::to_string).transpose()?,
            seconds(r.next_at),
            seconds(r.snooze_at),
            r.waiting,
            seconds(r.nag_at),
            r.nags_left,
        ],
    )?;
    Ok(())
}

fn from_row(row: &Row) -> rusqlite::Result<Reminder> {
    let time = |name: &str| -> rusqlite::Result<Option<Timestamp>> {
        let seconds: Option<i64> = row.get(name)?;
        Ok(seconds.and_then(|s| Timestamp::from_second(s).ok()))
    };
    let repeat: Option<String> = row.get("repeat")?;
    let repeat = repeat
        .map(|json| serde_json::from_str(&json))
        .transpose()
        .map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, Box::new(e))
        })?;
    Ok(Reminder {
        id: row.get("id")?,
        text: row.get("text")?,
        repeat,
        next_at: time("next_at")?,
        snooze_at: time("snooze_at")?,
        waiting: row.get("waiting")?,
        nag_at: time("nag_at")?,
        nags_left: row.get("nags_left")?,
    })
}
