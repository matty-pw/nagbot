//! The actions the model may ask for. Nothing it asks for is trusted: every
//! call is parsed, checked against what the user wrote, and only then applied.
//! The reply always describes the row read back from the database.

use jiff::civil::{Date, Time, Weekday};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, ToSpan};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::llm::RawCall;
use crate::schedule::{self, Repeat, Rule, format_when, on_or_after, to_instant};
use crate::store::{Reminder, Store};
use crate::words::{self, Check, Excuse};

const DEFAULT_SNOOZE_MINS: i64 = 45;
const MAX_TEXT: usize = 200;
const YEAR_MINS: i64 = 366 * 24 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Create,
    List,
    Edit,
    Snooze,
    Complete,
    Delete,
    Undo,
    /// Just talk. Handled by the bot, since it changes nothing.
    Reply,
}

/// One struct for every tool keeps the parsing simple. Unknown fields are
/// rejected: a misspelt "repeat" must not silently become a one-off.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Args {
    pub id: Option<i64>,
    pub text: Option<String>,
    pub day: Option<String>,
    pub time: Option<String>,
    pub in_minutes: Option<i64>,
    pub repeat: Option<String>,
    pub days: Option<Vec<String>>,
    pub day_of_month: Option<i8>,
    pub skip_today: Option<bool>,
    pub reason: Option<String>,
    /// A line in character, shown above the confirmation.
    pub remark: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub tool: Tool,
    pub args: Args,
    /// The user answered a question about this, so don't ask it again.
    pub time_settled: bool,
    pub target_settled: bool,
}

impl Call {
    pub fn new(tool: Tool, args: Args) -> Self {
        Self { tool, args, time_settled: false, target_settled: false }
    }
}

/// What a question is waiting for.
#[derive(Debug, Clone, PartialEq)]
pub enum Need {
    MorningOrEvening(Time, Time),
    Time,
    Which,
}

/// Why a call wasn't carried out.
#[derive(Debug)]
pub enum Stop {
    /// Ask the user, then try again with the answer.
    Ask(String, Need),
    /// The model got the call wrong; it may try again.
    Invalid(String),
    /// Tell the user why nothing happened.
    Tell(String),
    Failed(anyhow::Error),
}

impl From<anyhow::Error> for Stop {
    fn from(error: anyhow::Error) -> Self {
        Stop::Failed(error)
    }
}

fn invalid<T>(message: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::Invalid(message.into()))
}

pub fn definitions() -> Value {
    let id = json!({ "type": "integer", "description": "Reminder number from the list. Leave out if unsure which one." });
    let day = json!({ "type": "string", "description": "today, tomorrow, day after tomorrow, a weekday like friday, or a date like 12 january. Leave out if the user gave no day." });
    let time =
        json!({ "type": "string", "description": "24-hour HH:MM. Only if the user gave a clock time." });
    let in_minutes = json!({ "type": "integer", "description": "For 'in 20 minutes' or 'in 2 hours': the delay in minutes. Don't combine with time." });
    let repeat =
        json!({ "type": "string", "enum": ["none", "daily", "weekdays", "weekends", "weekly", "monthly"] });
    let days = json!({ "type": "array", "items": { "type": "string", "enum": ["mon", "tue", "wed", "thu", "fri", "sat", "sun"] }, "description": "Only for weekly" });
    let day_of_month = json!({ "type": "integer", "description": "Only for monthly" });
    let tool = |name: &str, description: &str, mut properties: Value, required: &[&str]| {
        if !matches!(name, "reply" | "list_reminders") {
            properties["remark"] = json!({ "type": "string", "description": "One short sentence to the user, in your current mood. No times, dates or numbers." });
        }
        json!({ "type": "function", "function": {
            "name": name,
            "description": description,
            "parameters": { "type": "object", "properties": properties, "required": required },
        }})
    };
    json!([
        tool(
            "create_reminder",
            "Add a new reminder.",
            json!({
                "text": { "type": "string", "description": "What to do, short, e.g. 'revise chemistry'" },
                "day": day, "time": time, "in_minutes": in_minutes,
                "repeat": repeat, "days": days, "day_of_month": day_of_month,
            }),
            &["text"]
        ),
        tool("list_reminders", "Show the user their reminders.", json!({}), &[]),
        tool(
            "edit_reminder",
            "Change an existing reminder for good. Give only the fields that change.",
            json!({
                "id": id,
                "text": { "type": "string" },
                "day": day, "time": time, "in_minutes": in_minutes,
                "repeat": repeat, "days": days, "day_of_month": day_of_month,
            }),
            &[]
        ),
        tool(
            "snooze_reminder",
            "Remind again later, this once. Leave out both time and in_minutes if the user just says 'later'.",
            json!({
                "id": id, "in_minutes": in_minutes, "day": day, "time": time,
                "reason": { "type": "string", "enum": ["busy", "lazy", "none"] },
            }),
            &[]
        ),
        tool(
            "complete_reminder",
            "The user has done it, or wants to skip today's.",
            json!({
                "id": id,
                "skip_today": { "type": "boolean", "description": "true for 'skip today', false for 'done'" },
            }),
            &[]
        ),
        tool(
            "delete_reminder",
            "Remove a reminder completely, including future repeats.",
            json!({ "id": id }),
            &[]
        ),
        tool("undo", "Reverse the last change.", json!({}), &[]),
        tool(
            "reply",
            "Say something without changing any reminder: small talk, answering a question, or pushing back on an excuse.",
            json!({
                "text": { "type": "string" },
            }),
            &["text"]
        ),
    ])
}

/// Checks the shape of a call. The error text is written for the model.
pub fn parse(raw: &RawCall) -> Result<Call, String> {
    let tool = match raw.name.as_str() {
        "create_reminder" => Tool::Create,
        "list_reminders" => Tool::List,
        "edit_reminder" => Tool::Edit,
        "snooze_reminder" => Tool::Snooze,
        "complete_reminder" => Tool::Complete,
        "delete_reminder" => Tool::Delete,
        "undo" => Tool::Undo,
        "reply" => Tool::Reply,
        _ => return Err("There is no tool with that name.".into()),
    };
    let fields: Map<String, Value> = match raw.arguments.trim() {
        "" => Map::new(),
        text => serde_json::from_str(text).map_err(|_| "The arguments must be a JSON object.".to_owned())?,
    };
    let args =
        serde_json::from_value(Value::Object(tidy(fields))).map_err(|e| format!("Bad arguments: {e}"))?;
    Ok(Call::new(tool, args))
}

/// Small models fill unused fields with blanks and put numbers in quotes.
fn tidy(fields: Map<String, Value>) -> Map<String, Value> {
    fields
        .into_iter()
        .filter_map(|(key, value)| {
            let value = match value {
                Value::Null => return None,
                Value::String(s) if s.trim().is_empty() || s == "null" => return None,
                Value::Array(a) if a.is_empty() => return None,
                Value::String(s) if matches!(&*key, "id" | "in_minutes" | "day_of_month") => {
                    s.trim_start_matches('#').parse::<i64>().map_or(Value::String(s), Value::from)
                }
                other => other,
            };
            let unused = matches!(&*key, "in_minutes" | "day_of_month") && value == json!(0);
            (!unused).then_some((key, value))
        })
        .collect()
}

pub struct Context<'a> {
    pub store: &'a Store,
    pub tz: &'a TimeZone,
    /// When the message was sent, so "in 20 minutes" is right even if we were
    /// offline when it arrived.
    pub now: Timestamp,
    /// The user's words. Includes their previous message if we'd asked something.
    pub said: &'a str,
    pub group: i64,
}

impl Context<'_> {
    /// Carries out a call and returns the confirmation to show the user.
    pub fn run(&self, call: &Call) -> Result<String, Stop> {
        match call.tool {
            Tool::Create => self.create(call),
            Tool::List => Ok(self.list()?),
            Tool::Edit => self.edit(call),
            Tool::Snooze => self.snooze(call),
            Tool::Complete => self.complete(call),
            Tool::Delete => self.delete(call),
            Tool::Undo => self.undo(),
            Tool::Reply => invalid("reply changes nothing."),
        }
    }

    fn check_repeat(&self) -> Result<(), Stop> {
        if words::unsupported_repeat(self.said) {
            return Err(Stop::Tell(
                "I can only repeat daily, on chosen days of the week, or monthly, so I haven't \
                 changed anything."
                    .into(),
            ));
        }
        Ok(())
    }

    fn create(&self, call: &Call) -> Result<String, Stop> {
        self.check_repeat()?;
        let text = clean_text(call.args.text.as_deref().unwrap_or(""))?;
        let (next_at, repeat) = self.when(call, None)?;
        let new = Reminder { text, repeat, next_at: Some(next_at), ..Default::default() };
        let saved = self.store.create(self.group, &new)?;
        Ok(format!("✅ Saved {}", self.describe(&saved)))
    }

    fn edit(&self, call: &Call) -> Result<String, Stop> {
        let mut r = self.pick(call)?;
        let a = &call.args;
        if let Some(text) = &a.text {
            r.text = clean_text(text)?;
        }
        let moves = a.day.is_some()
            || a.time.is_some()
            || a.in_minutes.is_some()
            || a.repeat.is_some()
            || a.days.is_some()
            || a.day_of_month.is_some();
        if moves {
            self.check_repeat()?;
            let to_once = matches!(a.repeat.as_deref(), Some("none" | "once"));
            if to_once && r.repeat.is_some() && !words::wants_once(self.said) {
                return invalid(
                    "That would stop it repeating, which they didn't ask for. To miss just today, use \
                     complete_reminder with skip_today true.",
                );
            }
            let (next_at, repeat) = self.when(call, Some(&r))?;
            r.next_at = Some(next_at);
            r.repeat = repeat;
            r.settle();
        } else if a.text.is_none() {
            return invalid("Say what to change: text, day, time or repeat.");
        }
        if self.store.get(r.id)?.as_ref() == Some(&r) {
            return invalid("That changes nothing. Give the new text, day, time or repeat they asked for.");
        }
        let saved = self.store.change(self.group, &r)?;
        Ok(format!("✏️ Changed {}", self.describe(&saved)))
    }

    fn snooze(&self, call: &Call) -> Result<String, Stop> {
        if words::excuse(self.said) == Some(Excuse::Lazy) && !words::wants_delay(self.said) {
            return invalid("They made an excuse but didn't ask for a delay. Use reply to push back.");
        }
        if words::skips_today(self.said) {
            return invalid(
                "They are skipping today, not delaying. Use complete_reminder with skip_today true.",
            );
        }
        let mut r = self.pick(call)?;
        let a = &call.args;
        let until = if a.time.is_some() {
            let one_off = Call {
                args: Args { repeat: None, days: None, day_of_month: None, ..a.clone() },
                ..call.clone()
            };
            self.when(&one_off, None)?.0
        } else {
            let minutes = match a.in_minutes {
                // Any delay the user didn't state is the model's invention.
                Some(n) if call.time_settled => n,
                Some(n) => match words::durations(self.said).as_slice() {
                    [] => DEFAULT_SNOOZE_MINS,
                    [only] => *only,
                    many if many.contains(&n) => n,
                    _ => return Err(ask_time()),
                },
                None => words::durations(self.said).first().copied().unwrap_or(DEFAULT_SNOOZE_MINS),
            };
            self.after_minutes(minutes)?
        };
        if r.repeat.is_none() {
            // Moving a one-off's only alert, whether or not it has gone off yet.
            r.next_at = None;
        } else if !r.waiting && r.snooze_at.is_none() {
            // Snoozed early: this occurrence moves, later ones stay put.
            let today = self.today();
            match r.next_at.filter(|at| self.date_of(*at) == today) {
                Some(at) => r.next_at = r.repeat.as_ref().and_then(|p| p.next_after(at, self.tz)),
                None => {
                    return Err(Stop::Tell(format!("That one isn't due today.\n{}", self.describe(&r))));
                }
            }
        }
        r.settle();
        r.snooze_at = Some(until);
        let saved = self.store.change(self.group, &r)?;
        Ok(format!("💤 Snoozed {}", self.describe(&saved)))
    }

    fn complete(&self, call: &Call) -> Result<String, Stop> {
        let mut r = self.pick(call)?;
        let skip = call.args.skip_today.unwrap_or(false);
        let active = r.waiting || r.snooze_at.is_some();
        let due_today = r.next_at.filter(|at| self.date_of(*at) == self.today());

        let Some(repeat) = r.repeat.clone() else {
            if skip && !active && due_today.is_none() {
                return Err(Stop::Tell(format!("That one isn't due today.\n{}", self.describe(&r))));
            }
            self.store.delete(self.group, r.id)?;
            let verb = if skip { "⏭️ Skipped" } else { "✅ Done" };
            return Ok(format!("{verb}: #{} {}", r.id, r.text));
        };

        // "Done" settles what's outstanding. "Skip today" also drops anything
        // still to come today.
        if let Some(at) = due_today.filter(|_| skip || !active) {
            r.next_at = repeat.next_after(at, self.tz);
        } else if !active {
            return Err(Stop::Tell(format!("That one isn't due today.\n{}", self.describe(&r))));
        }
        r.settle();
        let saved = self.store.change(self.group, &r)?;
        let verb = if skip { "⏭️ Skipped for today:" } else { "✅ Done:" };
        Ok(format!("{verb} {}", self.describe(&saved)))
    }

    fn delete(&self, call: &Call) -> Result<String, Stop> {
        let r = self.pick(call)?;
        self.store.delete(self.group, r.id)?;
        Ok(format!("🗑️ Deleted #{} {}\nSay \"undo\" to get it back.", r.id, r.text))
    }

    fn undo(&self) -> Result<String, Stop> {
        let (now, tz) = (self.now, self.tz);
        let undone = self.store.undo(|r| {
            // Time has passed since this was saved. Don't replay old alerts.
            if r.next_at.is_some_and(|at| at <= now) {
                r.next_at = r.repeat.as_ref().and_then(|p| p.next_after(now, tz));
                r.waiting |= r.repeat.is_none();
            }
            if r.snooze_at.is_some_and(|at| at <= now) {
                r.snooze_at = None;
                r.waiting = true;
            }
            r.nag_at = None;
            r.nags_left = 0;
        })?;
        if undone.is_empty() {
            return Err(Stop::Tell("There's nothing to undo.".into()));
        }
        let lines: Vec<_> = undone
            .iter()
            .map(|(id, row)| match row {
                Some(r) => format!("↩️ Restored {}", self.describe(r)),
                None => format!("↩️ Removed #{id}, which you had just added."),
            })
            .collect();
        Ok(lines.join("\n"))
    }

    pub fn list(&self) -> anyhow::Result<String> {
        let all = self.store.list()?;
        if all.is_empty() {
            return Ok("You have no reminders.".into());
        }
        let lines: Vec<_> = all.iter().map(|r| self.describe(r)).collect();
        Ok(format!("📋 Your reminders\n{}", lines.join("\n")))
    }

    /// The exact state of a saved reminder, for the user to check.
    pub fn describe(&self, r: &Reminder) -> String {
        let mut parts = Vec::new();
        if let Some(at) = r.snooze_at {
            parts.push(format!("snoozed until {}", format_when(at, self.tz)));
        } else if r.waiting {
            parts.push("waiting for you to say done".into());
        }
        if let Some(at) = r.next_at {
            let prefix = if parts.is_empty() { "" } else { "then " };
            parts.push(format!("{prefix}{}", format_when(at, self.tz)));
        }
        match &r.repeat {
            Some(repeat) => {
                parts.push(format!("repeats {} at {}", repeat.describe(), repeat.time.strftime("%H:%M")))
            }
            None => parts.push("once".into()),
        }
        format!("#{} {}\n    {}", r.id, r.text, parts.join(", "))
    }

    fn today(&self) -> Date {
        self.date_of(self.now)
    }

    fn date_of(&self, at: Timestamp) -> Date {
        at.to_zoned_datetime(self.tz.clone()).date()
    }

    /// Finds the reminder a call is about, asking if it isn't obvious.
    fn pick(&self, call: &Call) -> Result<Reminder, Stop> {
        let all = self.store.list()?;
        if all.is_empty() {
            return Err(Stop::Tell("You have no reminders.".into()));
        }
        let waiting: Vec<_> = all.iter().filter(|r| r.waiting).collect();
        let named: Vec<_> = all.iter().filter(|r| words::mentions_text(self.said, &r.text)).collect();
        let answers_alert = matches!(call.tool, Tool::Snooze | Tool::Complete);

        let Some(id) = call.args.id else {
            return match (named.as_slice(), waiting.as_slice(), all.as_slice()) {
                ([only], _, _) => Ok((*only).clone()),
                ([], [only], _) if answers_alert => Ok((*only).clone()),
                (_, _, [only]) => Ok(only.clone()),
                ([], [], _) | ([], _, _) if !answers_alert || waiting.is_empty() => {
                    Err(self.ask_which(all.iter()))
                }
                ([], _, _) => Err(self.ask_which(waiting.into_iter())),
                _ => Err(self.ask_which(named.into_iter())),
            };
        };
        let Some(chosen) = all.iter().find(|r| r.id == id) else {
            return invalid(format!("There is no reminder {id}. Use a number from the list."));
        };

        // The model picked one. Was it a guess between equals?
        let said_which = call.target_settled
            || words::names_id(self.said, id)
            || self
                .said
                .to_lowercase()
                .split_whitespace()
                .any(|w| matches!(w, "all" | "both" | "everything"));
        if !said_which {
            // "Remind me again at 4" is about the one that just went off.
            if let (true, [], [only], false) =
                (answers_alert, named.as_slice(), waiting.as_slice(), chosen.waiting)
            {
                return Ok((*only).clone());
            }
            if named.len() > 1 && named.iter().any(|r| r.id == id) {
                return Err(self.ask_which(named.into_iter()));
            }
            if answers_alert && named.is_empty() && waiting.len() > 1 {
                return Err(self.ask_which(waiting.into_iter()));
            }
        }
        Ok(chosen.clone())
    }

    fn ask_which<'r>(&self, options: impl Iterator<Item = &'r Reminder>) -> Stop {
        let lines: Vec<_> = options.map(|r| self.describe(r)).collect();
        Stop::Ask(format!("Which one? Send me its number.\n{}", lines.join("\n")), Need::Which)
    }

    fn after_minutes(&self, minutes: i64) -> Result<Timestamp, Stop> {
        if !(1..=YEAR_MINS).contains(&minutes) {
            return invalid("in_minutes must be between 1 and one year.");
        }
        // Whole days keep the same clock time even if the clocks change.
        if minutes % 1440 == 0 {
            let local = self.now.to_zoned_datetime(self.tz.clone());
            if let Ok(at) = local.checked_add((minutes / 1440).days()) {
                return Ok(at.timestamp());
            }
        }
        Ok(self.now + SignedDuration::from_mins(minutes))
    }

    /// Works out the first alert and repeat rule. `current` is the reminder
    /// being edited, which fills in whatever the user didn't mention.
    fn when(&self, call: &Call, current: Option<&Reminder>) -> Result<(Timestamp, Option<Repeat>), Stop> {
        let a = &call.args;
        let said_durations = words::durations(self.said);
        let old_repeat = current.and_then(|r| r.repeat.as_ref());
        let old_local =
            current.and_then(Reminder::next_alert).map(|at| at.to_zoned_datetime(self.tz.clone()).datetime());

        if let Some(proposed) = a.in_minutes.filter(|_| a.time.is_none() || !said_durations.is_empty()) {
            let minutes = match said_durations.as_slice() {
                _ if call.time_settled => proposed,
                [only] => *only,
                many if many.contains(&proposed) => proposed,
                _ => return Err(ask_time()),
            };
            return Ok((self.after_minutes(minutes)?, old_repeat.cloned()));
        }

        let old_time = old_repeat.map(|p| p.time).or(old_local.map(|l| l.time()));
        let time = match &a.time {
            None => old_time.ok_or_else(ask_time)?,
            Some(text) => {
                let Some(time) = parse_time(text) else {
                    return invalid("time must be 24-hour HH:MM.");
                };
                if call.time_settled || Some(time) == old_time {
                    time
                } else {
                    match words::check_time(time, self.said) {
                        Check::Clear(time) => time,
                        Check::Ambiguous(am, pm) => return Err(ask_half(am, pm)),
                        Check::NotSaid => return Err(ask_time()),
                    }
                }
            }
        };

        let rule = self.rule(a, old_repeat)?;
        let day = a.day.as_deref().map(|d| self.parse_day(d, time)).transpose()?;

        if let Some(rule) = rule {
            let repeat = Repeat { rule, time };
            // "every weekday starting monday" begins from that date.
            // Models add a start day nobody mentioned, so check for one.
            let start = day
                .filter(|_| words::mentions_a_day(self.said))
                .and_then(|d| to_instant(d, Time::midnight(), self.tz))
                .map(|at| at - SignedDuration::from_secs(1))
                .map_or(self.now, |at| at.max(self.now));
            let Some(next) = repeat.next_after(start, self.tz) else {
                return invalid("That repeat pattern never happens.");
            };
            return Ok((next, Some(repeat)));
        }

        let date = day.or(old_local.map(|l| l.date()).filter(|_| old_repeat.is_none()));
        let at = match date {
            Some(date) => to_instant(date, time, self.tz),
            None => Repeat { rule: Rule::Daily, time }.next_after(self.now, self.tz),
        };
        let Some(at) = at else {
            return invalid("That date is out of range.");
        };
        if at <= self.now {
            return Err(Stop::Tell(format!(
                "{} has already passed, so I haven't changed anything. When did you mean?",
                format_when(at, self.tz)
            )));
        }
        Ok((at, None))
    }

    fn rule(&self, a: &Args, old: Option<&Repeat>) -> Result<Option<Rule>, Stop> {
        let listed = a.days.iter().flatten().map(|d| parse_weekday(d)).collect::<Option<Vec<_>>>();
        let Some(listed) = listed else {
            return invalid("days must be names like mon or thu.");
        };
        let mut days: Vec<i8> = listed.iter().map(|d| d.to_monday_one_offset()).collect();
        days.sort_unstable();
        days.dedup();
        let repeat = a.repeat.as_deref().map(str::to_lowercase);
        let rule = match repeat.as_deref() {
            None if !days.is_empty() => Rule::Weekly(days),
            None if a.day_of_month.is_some() => {
                return invalid("Set repeat to monthly to use day_of_month.");
            }
            None => return Ok(old.map(|p| p.rule.clone())),
            Some("none" | "once") => return Ok(None),
            Some("daily") => Rule::Daily,
            Some("weekdays") => Rule::Weekly(vec![1, 2, 3, 4, 5]),
            Some("weekends") => Rule::Weekly(vec![6, 7]),
            Some("weekly") => {
                if days.is_empty() {
                    match a.day.as_deref().and_then(parse_weekday) {
                        Some(day) => days.push(day.to_monday_one_offset()),
                        None => return invalid("weekly needs days, e.g. [\"mon\"]."),
                    }
                }
                Rule::Weekly(days)
            }
            Some("monthly") => {
                let from_day = || a.day.as_deref()?.parse::<Date>().ok().map(Date::day);
                match a.day_of_month.or_else(from_day) {
                    Some(day) if (1..=31).contains(&day) => Rule::Monthly(day),
                    _ => return invalid("monthly needs day_of_month from 1 to 31."),
                }
            }
            Some(_) => {
                return invalid(
                    "repeat must be none, daily, weekdays, weekends, weekly or monthly. Nothing else is supported: tell the user.",
                );
            }
        };
        Ok(Some(rule))
    }

    fn parse_day(&self, day: &str, time: Time) -> Result<Date, Stop> {
        let today = self.today();
        let day = day.trim().to_lowercase();
        let said = self.said.to_lowercase();
        let named: Vec<Weekday> = said
            .split(|c: char| !c.is_alphabetic())
            .filter(|w| w.len() >= 6 && w.ends_with("day"))
            .filter_map(parse_weekday)
            .collect();
        let said_today = ["today", "tonight", "this morning", "this afternoon", "this evening"]
            .iter()
            .any(|word| said.contains(word));
        if said_today && named.is_empty() && !said.contains("tomorrow") && day == "tomorrow" {
            return invalid("The user said today, not tomorrow. Use today as day.");
        }
        match day.as_str() {
            "today" | "tonight" => return Ok(today),
            "tomorrow" => return Ok(today.saturating_add(1.day())),
            _ => {}
        }
        if let Some(weekday) = parse_weekday(day.trim_start_matches("next ").trim_start_matches("this ")) {
            let date = on_or_after(today, weekday);
            let passed = to_instant(date, time, self.tz).is_none_or(|at| at <= self.now);
            return Ok(if passed || day.starts_with("next ") && date == today {
                date.saturating_add(7.days())
            } else {
                date
            });
        }
        if day == "day after tomorrow" || day == "the day after tomorrow" {
            return Ok(today.saturating_add(2.days()));
        }
        if let Some((month, number)) = words::month_and_day(&day) {
            let on = |year| Date::new(year, month, number).ok();
            return match on(today.year()).filter(|d| *d >= today).or_else(|| on(today.year() + 1)) {
                Some(date) => Ok(date),
                None => invalid("That date doesn't exist."),
            };
        }
        let Ok(date) = day.parse::<Date>() else {
            return invalid("day must be today, tomorrow, a weekday, or YYYY-MM-DD.");
        };
        // Small models are poor at calendar sums, so check their dates.
        if let [weekday] = named.as_slice()
            && date.weekday() != *weekday
        {
            return invalid("That date is not the weekday the user said. Use the weekday's name as day.");
        }
        if named.is_empty()
            && said.contains("tomorrow")
            && !said.contains("after tomorrow")
            && date != today.saturating_add(1.day())
        {
            return invalid("The user said tomorrow. Use tomorrow as day.");
        }
        Ok(date)
    }
}

pub fn ask_half(am: Time, pm: Time) -> Stop {
    Stop::Ask(
        format!("Do you mean {} or {}?", am.strftime("%H:%M (am)"), pm.strftime("%H:%M (pm)")),
        Need::MorningOrEvening(am, pm),
    )
}

fn ask_time() -> Stop {
    Stop::Ask("What time?".into(), Need::Time)
}

fn clean_text(text: &str) -> Result<String, Stop> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match text.chars().count() {
        0 => invalid("text is required: what should the user be reminded to do?"),
        1..=MAX_TEXT => Ok(text),
        _ => invalid(format!("text must be at most {MAX_TEXT} characters.")),
    }
}

fn parse_time(text: &str) -> Option<Time> {
    let (hour, minute) = text.trim().split_once(':')?;
    let minute = minute.get(..2)?;
    Time::new(hour.parse().ok()?, minute.parse().ok()?, 0, 0).ok()
}

fn parse_weekday(name: &str) -> Option<Weekday> {
    Some(match name.trim().to_lowercase().get(..3)? {
        "mon" => Weekday::Monday,
        "tue" => Weekday::Tuesday,
        "wed" => Weekday::Wednesday,
        "thu" => Weekday::Thursday,
        "fri" => Weekday::Friday,
        "sat" => Weekday::Saturday,
        "sun" => Weekday::Sunday,
        _ => return None,
    })
}

/// A compact list for the model's prompt.
pub fn brief(r: &Reminder, tz: &TimeZone) -> String {
    let when = r.next_alert().map_or("already sent".into(), |at| schedule::format_when(at, tz));
    let repeat = r.repeat.as_ref().map(|p| format!(", {}", p.describe())).unwrap_or_default();
    let waiting = if r.waiting { ", WAITING for the user's answer" } else { "" };
    format!("#{} \"{}\": {when}{repeat}{waiting}", r.id, r.text)
}
