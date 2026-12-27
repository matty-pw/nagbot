//! Ties everything together: one loop answers messages, another fires
//! reminders. The reminder loop never needs the model in order to work.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::time::Duration;

use anyhow::Result;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use tokio::time::{sleep, timeout};

use crate::clock::Clock;
use crate::llm::{Message, Model, RawCall};
use crate::messenger::{Incoming, Messenger};
use crate::mood;
use crate::schedule::{self, Event, format_when};
use crate::store::{Reminder, Store};
use crate::tools::{self, Args, Call, Context, Need, Stop, Tool};
use crate::words::{self, Excuse};

const TICK: Duration = Duration::from_secs(5);
/// A reminder waits this long for a witty line, then goes out plain.
const BANTER_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_INPUT: usize = 1000;
/// Kept in memory only, and small enough for a 4K context.
const HISTORY: usize = 4;
const LISTED: usize = 20;
const MAX_CALLS: usize = 5;
const MODEL_TURNS: usize = 3;

const HELP: &str = "\
Just talk to me: \"remind me to revise at 7pm every weekday\", \"done\", \"I'm busy, \
remind me later\", \"skip today\", \"move it to 8pm\", \"undo\".

These work even if my brain is offline:
/list - show your reminders
/done 3 - mark number 3 as done
/delete 3 - delete number 3
/undo - reverse the last change
/calm - drop the act and stop nagging
/nag - bring the attitude back
/help - this message";

const PROMPT: &str = "\
You are Nagbot, a reminder assistant with a personality, chatting with one person.

Tools:
- Always call a tool. Only the tools change anything, so never use reply to say you have done something.
- Reminders marked WAITING have just gone off. Short answers such as \"done\" or \"later\" are about those.
- \"later\" or \"I'm busy\" about a reminder: snooze_reminder. \"done\", \"finished\": complete_reminder. \"skip today\", \"not today\", \"no gym today\": complete_reminder with skip_today true. \"move it to\", \"change it to\": edit_reminder. \"cancel\", \"get rid of\": delete_reminder.
- Copy times as the user gave them. Never invent a time or a day. British \"half 7\" means 7:30.
- If they gave no time for a new reminder, still call create_reminder without a time; the app will ask.
- Several requests in one message need several tool calls.
- If they only make an excuse (\"too lazy\", \"can't be bothered\") without asking for a delay, use reply: push back and tell them to get on with it.
- Repeats can only be daily, on chosen weekdays, or monthly. If asked for anything else, use reply to say so.

Give a remark with every change. Style: one or two short sentences, plain text, British English. Don't state times or dates: the app shows them. \
Tease them about the excuse, never about who they are, their looks, their health or their intelligence. \
If they seem upset, unwell or struggling, drop the act completely and be kind.";

struct Pending {
    call: Call,
    need: Need,
}

/// One exchange. The model sees its past tool calls as tool calls, never the
/// app's formatted confirmations: shown those, it starts writing fake ones.
struct Turn {
    said: String,
    calls: Vec<RawCall>,
    reply: String,
}

#[derive(Default)]
struct Memory {
    history: VecDeque<Turn>,
    pending: Option<Pending>,
    /// What the model called this turn, kept until the turn is remembered.
    calls: Vec<RawCall>,
    /// Sending just failed, so skip the banter and retry quickly.
    send_failed: bool,
}

pub struct Bot<M, L, C> {
    pub messenger: M,
    pub model: L,
    pub clock: C,
    pub store: Store,
    tz: TimeZone,
    memory: RefCell<Memory>,
}

impl<M: Messenger, L: Model, C: Clock> Bot<M, L, C> {
    pub fn new(messenger: M, model: L, clock: C, store: Store, tz: TimeZone) -> Self {
        Self { messenger, model, clock, store, tz, memory: RefCell::default() }
    }

    /// Runs both loops on one task. They take turns whenever one is waiting,
    /// so a slow model reply doesn't hold up a reminder, and no locks are needed.
    pub async fn run(&self) {
        tokio::join!(self.listen(), self.watch_clock());
    }

    async fn watch_clock(&self) {
        loop {
            if let Err(error) = self.tick().await {
                tracing::error!("could not process reminders: {error:#}");
            }
            sleep(TICK).await;
        }
    }

    async fn listen(&self) {
        loop {
            match self.messenger.receive().await {
                Ok(messages) => {
                    for message in messages {
                        self.on_message(&message).await;
                    }
                }
                Err(error) => {
                    tracing::warn!("could not fetch messages: {error:#}");
                    sleep(TICK).await;
                }
            }
        }
    }

    // ---- Reminders ----------------------------------------------------

    /// Sends whatever is due. State is saved only after Telegram accepts the
    /// message: a crash in between can repeat a reminder, but never lose one.
    pub async fn tick(&self) -> Result<()> {
        for reminder in self.store.list()? {
            let now = self.clock.now();
            let nagging = !mood::is_gentle(&self.store)?;
            let Some((event, after)) = schedule::due(&reminder, now, &self.tz, nagging) else {
                continue;
            };
            if event == Event::Quiet {
                self.store.save_quietly(&after)?;
                continue;
            }
            let text = self.compose(&reminder, &event).await?;
            // The user may have answered or edited it while we were composing.
            if self.store.get(reminder.id)?.as_ref() != Some(&reminder) {
                continue;
            }
            let sent = self.messenger.send(&text).await;
            self.memory.borrow_mut().send_failed = sent.is_err();
            if let Err(error) = sent {
                tracing::warn!("could not send a reminder, will retry: {error:#}");
                continue;
            }
            if self.store.get(reminder.id)?.as_ref() == Some(&reminder) {
                self.store.save_quietly(&after)?;
            }
        }
        Ok(())
    }

    async fn compose(&self, r: &Reminder, event: &Event) -> Result<String> {
        let fact = match event {
            Event::Alert { late_since: Some(at) } => {
                format!("⏰ {} (#{})\nLate: this was due {}.", r.text, r.id, format_when(*at, &self.tz))
            }
            Event::Nag => format!("👀 Still waiting: {} (#{})", r.text, r.id),
            _ => format!("⏰ {} (#{})", r.text, r.id),
        };
        let situation = match event {
            Event::Nag => format!(
                "They have ignored your reminder to \"{}\". Nag them about it, more annoyed than before.",
                r.text
            ),
            _ => format!("It is time for them to \"{}\". Tell them to do it now.", r.text),
        };
        let skip_banter = self.memory.borrow().send_failed;
        let banter = if skip_banter { None } else { self.banter(&situation).await? };
        Ok(join(banter, &fact))
    }

    /// One line in character, or `None` if the model is slow, down, or in
    /// gentle mode. The facts are always added separately, by code.
    async fn banter(&self, situation: &str) -> Result<Option<String>> {
        if mood::is_gentle(&self.store)? {
            return Ok(None);
        }
        let mood = mood::describe(mood::level(&self.store, self.clock.now())?);
        let messages = [
            Message::System(PROMPT.into()),
            Message::User(format!(
                "[{situation}\nYour mood: {mood}.\nWrite only your message to them: one short \
                 sentence, no times, dates or numbers.]"
            )),
        ];
        let line = match timeout(BANTER_TIMEOUT, self.model.chat(&messages, false)).await {
            Ok(Ok(reply)) => reply.text.trim().trim_matches('"').to_owned(),
            Ok(Err(error)) => {
                tracing::warn!("no banter: {error:#}");
                return Ok(None);
            }
            Err(_) => {
                tracing::warn!("no banter: the model took too long");
                return Ok(None);
            }
        };
        // A digit is probably a time, and only code may state those.
        Ok(is_banter(&line).then_some(line))
    }

    // ---- Conversation -------------------------------------------------

    pub async fn on_message(&self, message: &Incoming) {
        let reply = match &message.text {
            None => "I can only read text messages.".to_owned(),
            Some(text) if text.chars().count() > MAX_INPUT => {
                "That's a bit long for me. Can you shorten it?".to_owned()
            }
            Some(text) => {
                let sent_at = message.sent_at.min(self.clock.now());
                let reply = self.reply(text, sent_at).await.unwrap_or_else(|error| {
                    tracing::error!("could not handle a message: {error:#}");
                    "Something went wrong on my side. Check /list to see what's saved.".into()
                });
                self.remember(text, &reply);
                reply
            }
        };
        for attempt in 1..=3 {
            match self.messenger.send(&reply).await {
                Ok(()) => return,
                Err(error) => {
                    tracing::warn!("could not send a reply (attempt {attempt}): {error:#}")
                }
            }
            sleep(Duration::from_secs(attempt)).await;
        }
    }

    async fn reply(&self, text: &str, now: Timestamp) -> Result<String> {
        let group = self.store.new_group()?;
        let pending = self.memory.borrow_mut().pending.take();

        // Things code can handle alone, so they always work.
        if let Some(answer) = self.command(text, now, group)? {
            return Ok(answer);
        }
        if words::wants_peace(text) {
            return self.calm_down();
        }
        if words::is_undo(text) {
            return self.run_direct(Call::new(Tool::Undo, Args::default()), text, now, group);
        }
        if let Some(call) = pending.and_then(|p| answer_question(p, text)) {
            return self.run_direct(call, text, now, group);
        }

        let excuse = words::excuse(text);
        if let Some(excuse) = excuse {
            mood::heard_excuse(&self.store, now, excuse)?;
        }
        self.ask_model(text, now, group, excuse).await
    }

    fn calm_down(&self) -> Result<String> {
        mood::set_gentle(&self.store, true)?;
        Ok("Okay, I'll stop. No more nagging, and I'll keep it plain from now on. Your reminders \
            will still arrive on time; use /delete to remove any. Send /nag if you ever want the \
            attitude back."
            .into())
    }

    /// Slash commands. Returns `None` if this isn't one.
    fn command(&self, text: &str, now: Timestamp, group: i64) -> Result<Option<String>> {
        let Some(rest) = text.trim().strip_prefix('/') else {
            return Ok(None);
        };
        let mut parts = rest.split_whitespace();
        // Telegram may send "/list@my_bot".
        let name = parts.next().unwrap_or("").split('@').next().unwrap_or("").to_lowercase();
        let id = parts.next().and_then(words::bare_number);
        let direct = |tool| {
            let call = Call { target_settled: true, ..Call::new(tool, Args { id, ..Args::default() }) };
            self.run_direct(call, text, now, group)
        };
        let context = self.context(text, now, group);
        Ok(Some(match name.as_str() {
            "list" => context.list()?,
            "delete" | "done" if id.is_none() => {
                format!("Which one? For example: /{name} 3\n{}", context.list()?)
            }
            "delete" => direct(Tool::Delete)?,
            "done" => direct(Tool::Complete)?,
            "undo" => direct(Tool::Undo)?,
            "calm" => self.calm_down()?,
            "nag" => {
                mood::set_gentle(&self.store, false)?;
                "Oh, you missed me. The attitude is back.".into()
            }
            _ => HELP.into(),
        }))
    }

    fn context<'a>(&'a self, said: &'a str, now: Timestamp, group: i64) -> Context<'a> {
        Context { store: &self.store, tz: &self.tz, now, said, group }
    }

    /// Runs a call that didn't come from the model this turn.
    fn run_direct(&self, call: Call, said: &str, now: Timestamp, group: i64) -> Result<String> {
        match self.context(said, now, group).run(&call) {
            Ok(done) => {
                self.note_mood(&call, None, now)?;
                Ok(done)
            }
            Err(Stop::Ask(question, need)) => {
                self.memory.borrow_mut().pending = Some(Pending { call, need });
                Ok(question)
            }
            Err(Stop::Tell(text) | Stop::Invalid(text)) => Ok(text),
            Err(Stop::Failed(error)) => Err(error),
        }
    }

    fn note_mood(&self, call: &Call, already: Option<Excuse>, now: Timestamp) -> Result<()> {
        if call.tool == Tool::Complete && call.args.skip_today != Some(true) {
            mood::heard_done(&self.store, now)?;
        }
        // The model can spot excuses the word list misses.
        if already.is_none() && call.args.reason.as_deref() == Some("lazy") {
            mood::heard_excuse(&self.store, now, Excuse::Lazy)?;
        }
        Ok(())
    }

    async fn ask_model(
        &self,
        text: &str,
        now: Timestamp,
        group: i64,
        excuse: Option<Excuse>,
    ) -> Result<String> {
        let mut messages = self.prompt(text, now, excuse)?;
        let said = self.words_to_check(text);
        let context = self.context(&said, now, group);

        for turn in 1..=MODEL_TURNS {
            let mut reply = match self.model.chat(&messages, true).await {
                Ok(reply) => reply,
                Err(error) => {
                    tracing::warn!("the model is unavailable: {error:#}");
                    return self.without_model(text, now, group);
                }
            };
            reply.calls.truncate(MAX_CALLS);
            self.memory.borrow_mut().calls = reply.calls.clone();

            // Chat arrives through the reply tool, or as bare text from servers
            // that don't enforce tool use.
            let mut chat = reply.text.clone();
            let mut remark = None;
            let mut shown = Vec::new(); // what the user will see
            let mut finished = false; // at least one change was made
            let mut errors = Vec::new(); // what the model must fix
            for raw in &reply.calls {
                let call = match tools::parse(raw) {
                    Ok(call) => call,
                    Err(why) => {
                        errors.push((raw, why));
                        continue;
                    }
                };
                if call.tool == Tool::Reply {
                    chat = call.args.text.unwrap_or_default();
                    continue;
                }
                remark = remark.or(call.args.remark.clone());
                match context.run(&call) {
                    Ok(done) => {
                        self.note_mood(&call, excuse, now)?;
                        finished |= call.tool != Tool::List;
                        shown.push(done);
                    }
                    Err(Stop::Ask(question, need)) => {
                        let mut memory = self.memory.borrow_mut();
                        if memory.pending.is_none() {
                            memory.pending = Some(Pending { call, need });
                            shown.push(question);
                        } else {
                            shown.push("Then ask me again about the other one.".into());
                        }
                    }
                    Err(Stop::Tell(text)) => shown.push(text),
                    Err(Stop::Invalid(why)) => errors.push((raw, why)),
                    Err(Stop::Failed(error)) => return Err(error),
                }
            }

            if !shown.is_empty() {
                if !errors.is_empty() {
                    shown.push("I didn't understand the rest, so I left that alone.".into());
                }
                let facts = shown.join("\n");
                let asking = self.memory.borrow().pending.is_some();
                let wanted = finished && !asking && !mood::is_gentle(&self.store)?;
                let banter = remark.filter(|line| wanted && is_banter(line));
                return Ok(join(banter, &facts));
            }
            if errors.is_empty() {
                if !claims_a_change(&chat) {
                    return Ok(plain_reply(&chat));
                }
                if turn == MODEL_TURNS {
                    break;
                }
                // It says it did something, but it called nothing that could.
                messages.push(Message::Assistant { text: chat, calls: Vec::new() });
                messages.push(Message::User(
                    "[That changed nothing: you only talked about it. Call the right tool now, or \
                     use reply without claiming to have done anything.]"
                        .into(),
                ));
                continue;
            }
            tracing::debug!("the model made an invalid tool call; asking it to retry");
            messages.push(Message::Assistant { text: reply.text.clone(), calls: reply.calls.clone() });
            messages.extend(tool_errors(&reply.calls, &errors));
        }
        Ok("I couldn't work that one out, so nothing has changed. Could you put it another way?".into())
    }

    fn prompt(&self, text: &str, now: Timestamp, excuse: Option<Excuse>) -> Result<Vec<Message>> {
        // The fixed part comes first so the server can cache it between messages.
        let mut messages = vec![Message::System(PROMPT.into())];
        for turn in &self.memory.borrow().history {
            messages.push(Message::User(turn.said.clone()));
            messages.push(Message::Assistant { text: String::new(), calls: turn.calls.clone() });
            messages.extend(turn.calls.iter().map(|call| Message::ToolResult {
                call_id: call.id.clone(),
                text: if turn.reply.contains('?') {
                    format!("The user was asked: {}", turn.reply)
                } else {
                    "OK".into()
                },
            }));
        }
        let all = self.store.list()?;
        let mut list: Vec<_> = all.iter().take(LISTED).map(|r| tools::brief(r, &self.tz)).collect();
        if list.is_empty() {
            list.push("none".into());
        }
        let mood = if mood::is_gentle(&self.store)? {
            "calm and plain. No teasing or nagging at all"
        } else if excuse == Some(Excuse::Busy) {
            "understanding: they are genuinely busy, so go easy on them"
        } else {
            mood::describe(mood::level(&self.store, now)?)
        };
        messages.push(Message::User(format!(
            "[Now: {}\nReminders:\n{}\nYour mood: {mood}.]\n\n{text}",
            now.to_zoned_datetime(self.tz.clone()).strftime("%A %-d %B %Y, %H:%M"),
            list.join("\n"),
        )));
        Ok(messages)
    }

    /// The words a time must appear in. If we just asked a question, the time
    /// may be in the message before it.
    fn words_to_check(&self, text: &str) -> String {
        match self.memory.borrow().history.back() {
            Some(last) if last.reply.contains('?') => format!("{text} . {}", last.said),
            _ => text.to_owned(),
        }
    }

    /// The model is down: handle the two most common answers, else explain.
    fn without_model(&self, text: &str, now: Timestamp, group: i64) -> Result<String> {
        let words = text.to_lowercase();
        let has =
            |options: &[&str]| words::word_count(text) <= 6 && options.iter().any(|w| words.contains(w));
        let waiting = self.store.list()?.iter().filter(|r| r.waiting).count();
        if waiting > 0 && has(&["done", "finished"]) && !has(&["not", "n't"]) {
            return self.run_direct(Call::new(Tool::Complete, Args::default()), text, now, group);
        }
        if waiting > 0 && has(&["later", "busy", "snooze"]) {
            return self.run_direct(Call::new(Tool::Snooze, Args::default()), text, now, group);
        }
        Ok("My brain is offline, so I can't work that out and nothing has changed. Your reminders \
            will still arrive. /list, /done, /delete and /undo still work."
            .into())
    }

    fn remember(&self, said: &str, reply: &str) {
        let short = |text: &str| text.chars().take(300).collect::<String>();
        let mut memory = self.memory.borrow_mut();
        let mut calls = std::mem::take(&mut memory.calls);
        if calls.is_empty() {
            // Code answered this one. Say so, without wording it could copy.
            let arguments = r#"{"text":"(The app dealt with this.)"}"#.into();
            calls.push(RawCall { id: "app".into(), name: "reply".into(), arguments });
        }
        memory.history.push_back(Turn { said: short(said), calls, reply: short(reply) });
        while memory.history.len() > HISTORY {
            memory.history.pop_front();
        }
    }
}

/// Tries to read a short message as the answer to the question we asked.
/// Anything longer, or with a day in it, goes to the model as usual.
fn answer_question(pending: Pending, text: &str) -> Option<Call> {
    let Pending { mut call, need } = pending;
    let lower = text.to_lowercase();
    let names_a_day = lower.contains("day") || lower.contains("tomorrow");
    if words::word_count(text) > 4 || names_a_day && need != Need::Which {
        return None;
    }
    match need {
        Need::Which => {
            call.args.id = Some(words::bare_number(text)?);
            call.target_settled = true;
        }
        Need::MorningOrEvening(am, pm) => {
            let time = words::pick_half(text, am, pm)?;
            call.args.time = Some(time.strftime("%H:%M").to_string());
            call.time_settled = true;
        }
        Need::Time => {
            if let [minutes] = words::durations(text).as_slice() {
                call.args.in_minutes = Some(*minutes);
                call.args.time = None;
                call.time_settled = true;
            } else if let [mention] = words::clock_mentions(text).as_slice() {
                // If this is still ambiguous, running the call asks again.
                let time = mention.options.first()?;
                call.args.time = Some(time.strftime("%H:%M").to_string());
                call.args.in_minutes = None;
            } else {
                return None;
            }
        }
    }
    Some(call)
}

/// True if chat says that something was saved or changed. Only code may say
/// that, so the model is made to try again.
fn claims_a_change(text: &str) -> bool {
    const CLAIMS: [&str; 22] = [
        "i've set",
        "i have set",
        "i've added",
        "i've saved",
        "i've deleted",
        "i've snoozed",
        "i've moved",
        "i've changed",
        "i've updated",
        "i've marked",
        "i've skipped",
        "i've removed",
        "i've got that",
        "i'll mark",
        "i'll remind",
        "i'll set",
        "i'll snooze",
        "i'll add",
        "i'll nudge",
        "reminder set",
        "got yourself a reminder",
        "i'll make sure you",
    ];
    let lower = text.to_lowercase().replace('’', "'");
    CLAIMS.iter().any(|claim| lower.contains(claim)) || has_app_marks(text)
}

/// The symbols that start the app's own confirmations.
fn has_app_marks(text: &str) -> bool {
    ["✅", "💤", "✏", "🗑", "⏭", "↩", "⏰", "📋", "👀"].iter().any(|mark| text.contains(mark))
}

fn is_banter(text: &str) -> bool {
    !text.trim().is_empty()
        && text.chars().count() <= 300
        && !text.contains(|c: char| c.is_ascii_digit())
        && !has_app_marks(text)
}

fn plain_reply(text: &str) -> String {
    match text.trim() {
        "" => "I didn't catch that. Could you put it another way?".into(),
        text => text.chars().take(800).collect(),
    }
}

fn tool_errors(calls: &[RawCall], errors: &[(&RawCall, String)]) -> Vec<Message> {
    calls
        .iter()
        .map(|call| {
            let why = errors.iter().find(|(raw, _)| *raw == call).map_or("Not run.", |(_, why)| why);
            Message::ToolResult {
                call_id: call.id.clone(),
                text: format!("Error, nothing was changed. {why}"),
            }
        })
        .collect()
}

fn join(banter: Option<String>, facts: &str) -> String {
    match banter {
        Some(line) => format!("{line}\n\n{facts}"),
        None => facts.to_owned(),
    }
}
