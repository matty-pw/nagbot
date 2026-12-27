//! Pure date and time rules: no database, network or model in here.
//!
//! One-off reminders are stored as an exact instant. Recurring ones are stored
//! as a rule plus a *local* time, and the next instant is worked out from that.
//! This is what keeps "7pm every day" at 7pm when the clocks change.

use jiff::civil::{Date, Time, Weekday};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use serde::{Deserialize, Serialize};

use crate::store::Reminder;

/// A recurring reminder missed by more than this is skipped, not sent late.
const CATCH_UP: SignedDuration = SignedDuration::from_hours(12);
/// Small delays (a slow model, a restart) aren't worth calling "late".
const LATE_AFTER: SignedDuration = SignedDuration::from_mins(5);
pub const NAG_EVERY: SignedDuration = SignedDuration::from_mins(20);
pub const NAGS: u8 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Rule {
    Daily,
    /// Days of the week, 1 = Monday to 7 = Sunday, sorted.
    Weekly(Vec<i8>),
    /// Day of the month. The 31st becomes the last day of shorter months.
    Monthly(i8),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repeat {
    pub rule: Rule,
    pub time: Time,
}

impl Repeat {
    fn matches(&self, date: Date) -> bool {
        match &self.rule {
            Rule::Daily => true,
            Rule::Weekly(days) => days.contains(&date.weekday().to_monday_one_offset()),
            Rule::Monthly(day) => date.day() == (*day).min(date.days_in_month()),
        }
    }

    /// The first occurrence strictly after `after`, or `None` if the rule can
    /// never match (for example, a weekly rule with no days).
    pub fn next_after(&self, after: Timestamp, tz: &TimeZone) -> Option<Timestamp> {
        let first = after.to_zoned_datetime(tz.clone()).date();
        // Every valid rule matches within 31 days; 62 leaves plenty of room.
        (0..62).find_map(|offset| {
            let date = first.checked_add(offset.days()).ok()?;
            let at = self
                .matches(date)
                .then(|| to_instant(date, self.time, tz))??;
            (at > after).then_some(at)
        })
    }

    pub fn describe(&self) -> String {
        match &self.rule {
            Rule::Daily => "every day".into(),
            Rule::Weekly(days) => match days.as_slice() {
                [1, 2, 3, 4, 5] => "every weekday (Mon to Fri)".into(),
                [6, 7] => "every weekend (Sat and Sun)".into(),
                [1, 2, 3, 4, 5, 6, 7] => "every day".into(),
                days => {
                    let names: Vec<_> = days.iter().map(|d| day_name(*d)).collect();
                    format!("every {}", names.join(", "))
                }
            },
            Rule::Monthly(day) if *day > 28 => {
                format!("monthly on day {day} (or the last day of shorter months)")
            }
            Rule::Monthly(day) => format!("monthly on day {day}"),
        }
    }
}

fn day_name(day: i8) -> &'static str {
    match day {
        1 => "Mon",
        2 => "Tue",
        3 => "Wed",
        4 => "Thu",
        5 => "Fri",
        6 => "Sat",
        _ => "Sun",
    }
}

/// Turns a local date and time into an instant. When the clocks go forward, a
/// time that doesn't exist moves an hour later. When they go back, a time that
/// happens twice means the first one.
pub fn to_instant(date: Date, time: Time, tz: &TimeZone) -> Option<Timestamp> {
    let zoned = tz
        .to_ambiguous_zoned_datetime(date.to_datetime(time))
        .compatible();
    zoned.ok().map(|z| z.timestamp())
}

/// The next date falling on `weekday`, counting `from` itself.
pub fn on_or_after(from: Date, weekday: Weekday) -> Date {
    let ahead = weekday.since(from.weekday());
    from.saturating_add(i64::from(ahead).days())
}

/// For example "Mon 28 Dec 2026 at 19:00".
pub fn format_when(at: Timestamp, tz: &TimeZone) -> String {
    at.to_zoned_datetime(tz.clone())
        .strftime("%a %-d %b %Y at %H:%M")
        .to_string()
}

pub fn is_quiet(at: Timestamp, tz: &TimeZone) -> bool {
    let hour = at.to_zoned_datetime(tz.clone()).hour();
    !(8..22).contains(&hour)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// Send the reminder. `late_since` is set if it should have gone earlier.
    Alert { late_since: Option<Timestamp> },
    /// The user ignored the last alert.
    Nag,
    /// Nothing to send, but the reminder's saved state moves on.
    Quiet,
}

/// Decides what, if anything, a reminder needs right now, and what it should
/// look like afterwards. The caller saves that only once the message is sent.
pub fn due(
    r: &Reminder,
    now: Timestamp,
    tz: &TimeZone,
    nagging: bool,
) -> Option<(Event, Reminder)> {
    let mut after = r.clone();
    let mut fired_for: Option<Timestamp> = None;

    if let Some(at) = r.snooze_at.filter(|at| *at <= now) {
        fired_for = Some(at);
        after.snooze_at = None;
    }

    if let Some(scheduled) = r.next_at.filter(|at| *at <= now) {
        match &r.repeat {
            None => {
                fired_for = Some(scheduled);
                after.next_at = None;
            }
            Some(repeat) => {
                // Only the most recent miss matters, however long we were off.
                let mut latest = scheduled;
                let mut next = repeat.next_after(latest, tz);
                while let Some(at) = next.filter(|at| *at <= now) {
                    latest = at;
                    next = repeat.next_after(latest, tz);
                }
                after.next_at = next;
                if now.duration_since(latest) <= CATCH_UP {
                    fired_for = Some(latest);
                    after.snooze_at = None; // the new occurrence replaces the old one
                }
            }
        }
    }

    if let Some(at) = fired_for {
        after.waiting = true;
        after.nag_at = nagging.then(|| now + NAG_EVERY);
        after.nags_left = if nagging { NAGS } else { 0 };
        let late_since = (now.duration_since(at) > LATE_AFTER).then_some(at);
        return Some((Event::Alert { late_since }, after));
    }

    if r.nag_at.is_some_and(|at| at <= now) {
        after.nags_left = r.nags_left.saturating_sub(1);
        after.nag_at = (after.nags_left > 0).then(|| now + NAG_EVERY);
        if nagging && r.waiting && !is_quiet(now, tz) {
            return Some((Event::Nag, after));
        }
        // Too late in the day: drop the nags rather than save them for morning.
        after.nag_at = None;
        after.nags_left = 0;
        return Some((Event::Quiet, after));
    }

    (after != *r).then_some((Event::Quiet, after))
}
