//! Compares models on the same messages.
//!
//!   eval run LABEL            test the model at MODEL_URL, save results/LABEL.json
//!   eval blind LABEL LABEL    mix two models' replies so you can rate them blind
//!
//! It uses the real bot with a temporary database and no Telegram. The clock is
//! frozen at Monday 4 January 2027, 12:00. All messages are made up.

use std::cell::{Cell, RefCell};
use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use jiff::civil::{DateTime, Time};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use nagbot::bot::Bot;
use nagbot::clock::Clock;
use nagbot::config::Config;
use nagbot::llm::{Message, Model, OpenAiModel, Reply};
use nagbot::messenger::{Incoming, Messenger};
use nagbot::schedule::{Repeat, Rule};
use nagbot::store::{Reminder, Store};
use serde::{Deserialize, Serialize};

const NOW: &str = "2027-01-04T12:00";

#[derive(Deserialize)]
struct Case {
    say: String,
    /// Tools the model should call, in any order.
    tools: Vec<String>,
    /// Start with the three sample reminders.
    #[serde(default)]
    existing: bool,
    /// Which reminder to check. Defaults to the newest.
    id: Option<i64>,
    due: Option<String>,
    repeat: Option<String>,
    #[serde(default)]
    asks: bool,
    #[serde(default)]
    gone: bool,
    /// Written after the prompt was tuned, so a fairer test of it.
    #[serde(default)]
    fresh: bool,
}

#[derive(Serialize, Deserialize)]
struct Results {
    tools_correct: usize,
    tools_total: usize,
    outcomes_correct: usize,
    outcomes_total: usize,
    fresh_correct: usize,
    fresh_total: usize,
    first_answer_median_ms: u128,
    first_answer_p95_ms: u128,
    full_reply_median_ms: u128,
    full_reply_p95_ms: u128,
    mistakes: Vec<String>,
    personality: Vec<(String, String)>,
}

struct Frozen(Cell<Timestamp>);

impl Clock for Frozen {
    fn now(&self) -> Timestamp {
        self.0.get()
    }
}

/// The real model, with a record of what it asked for and how long it took.
struct Recorded {
    model: OpenAiModel,
    tools: RefCell<Vec<Vec<String>>>,
    first_answer: Cell<Option<Duration>>,
    failed: Cell<bool>,
}

impl Model for Recorded {
    async fn chat(&self, messages: &[Message], use_tools: bool) -> Result<Reply> {
        let start = Instant::now();
        let reply = self.model.chat(messages, use_tools).await;
        self.failed.set(self.failed.get() || reply.is_err());
        if let (true, Ok(reply)) = (use_tools, &reply) {
            if self.first_answer.get().is_none() {
                self.first_answer.set(Some(start.elapsed()));
            }
            self.tools.borrow_mut().push(reply.calls.iter().map(|c| c.name.clone()).collect());
        }
        reply
    }
}

#[derive(Default)]
struct Outbox(RefCell<Vec<String>>);

impl Messenger for Outbox {
    async fn receive(&self) -> Result<Vec<Incoming>> {
        Ok(vec![])
    }
    async fn send(&self, text: &str) -> Result<()> {
        self.0.borrow_mut().push(text.to_owned());
        Ok(())
    }
}

type TestBot = Bot<Outbox, Recorded, Frozen>;

fn local(text: &str, tz: &TimeZone) -> Result<Timestamp> {
    Ok(text.parse::<DateTime>()?.to_zoned_datetime(tz.clone())?.timestamp())
}

fn new_bot(config: &Config, existing: bool) -> Result<TestBot> {
    let tz = &config.tz;
    let store = Store::in_memory()?;
    if existing {
        let daily = |rule, hour| -> Result<Repeat> { Ok(Repeat { rule, time: Time::new(hour, 0, 0, 0)? }) };
        let samples = [
            Reminder {
                text: "revise chemistry".into(),
                repeat: Some(daily(Rule::Weekly(vec![1, 2, 3, 4, 5]), 12)?),
                next_at: Some(local("2027-01-05T12:00", tz)?),
                waiting: true,
                ..Default::default()
            },
            Reminder {
                text: "gym".into(),
                repeat: Some(daily(Rule::Daily, 18)?),
                next_at: Some(local("2027-01-04T18:00", tz)?),
                ..Default::default()
            },
            Reminder {
                text: "call mum".into(),
                next_at: Some(local("2027-01-06T20:00", tz)?),
                ..Default::default()
            },
        ];
        for sample in &samples {
            store.create(1, sample)?;
        }
    }
    let model = Recorded {
        model: OpenAiModel::new(&config.model_url, &config.model_name, config.model_timeout)?,
        tools: RefCell::default(),
        first_answer: Cell::new(None),
        failed: Cell::new(false),
    };
    Ok(Bot::new(Outbox::default(), model, Frozen(Cell::new(local(NOW, tz)?)), store, tz.clone()))
}

async fn say(bot: &TestBot, text: &str) -> String {
    let already = bot.messenger.0.borrow().len();
    bot.on_message(&Incoming { text: Some(text.into()), sent_at: bot.clock.now() }).await;
    bot.messenger.0.borrow()[already..].join("\n")
}

/// Checks what ended up in the database, or that the bot asked.
fn outcome(case: &Case, bot: &TestBot, reply: &str, tz: &TimeZone) -> Result<Option<bool>> {
    let all = bot.store.list()?;
    if case.asks {
        return Ok(Some(reply.contains('?') && all.is_empty()));
    }
    let id = case.id.or(all.iter().map(|r| r.id).max());
    let found = all.iter().find(|r| Some(r.id) == id);
    if case.gone {
        return Ok(Some(found.is_none() && all.len() == 2));
    }
    let Some(due) = &case.due else { return Ok(None) };
    let due = local(due, tz)?;
    Ok(Some(found.is_some_and(|r| {
        let repeats = r.repeat.as_ref().map(Repeat::describe);
        r.next_alert() == Some(due) && (case.repeat.is_none() || case.repeat == repeats)
    })))
}

async fn run(label: &str) -> Result<()> {
    let config = Config::load()?;
    let cases: Vec<Case> = serde_json::from_str(include_str!("../../eval/cases.json"))?;

    // The first request is slow while the prompt is read in, so don't time it.
    let warm_up = new_bot(&config, false)?;
    say(&warm_up, "hello").await;
    if warm_up.model.failed.get() {
        bail!("no answer from the model server; is it running, and are MODEL_URL and MODEL_NAME right?");
    }

    let (mut first, mut full) = (Vec::new(), Vec::new());
    let mut results = Results {
        tools_correct: 0,
        tools_total: cases.len(),
        outcomes_correct: 0,
        outcomes_total: 0,
        fresh_correct: 0,
        fresh_total: cases.iter().filter(|c| c.fresh).count(),
        first_answer_median_ms: 0,
        first_answer_p95_ms: 0,
        full_reply_median_ms: 0,
        full_reply_p95_ms: 0,
        mistakes: Vec::new(),
        personality: Vec::new(),
    };
    for case in &cases {
        let bot = new_bot(&config, case.existing)?;
        let start = Instant::now();
        let reply = say(&bot, &case.say).await;
        full.push(start.elapsed().as_millis());
        first.extend(bot.model.first_answer.get().map(|d| d.as_millis()));

        // Judge the first answer: a retry after an error is a mistake here.
        let mut called = bot.model.tools.borrow().first().cloned().unwrap_or_default();
        called.retain(|name| name != "reply"); // talking isn't an action
        let mut wanted = case.tools.clone();
        called.sort();
        wanted.sort();
        let tools_ok = called == wanted;
        let outcome = outcome(case, &bot, &reply, &config.tz)?;
        results.tools_correct += usize::from(tools_ok);
        results.outcomes_total += usize::from(outcome.is_some());
        results.outcomes_correct += usize::from(outcome == Some(true));
        results.fresh_correct += usize::from(case.fresh && tools_ok && outcome != Some(false));
        if !tools_ok || outcome == Some(false) {
            let reply = reply.replace('\n', " | ");
            results.mistakes.push(format!("{:?}: called {called:?}, replied: {reply}", case.say));
        }
        if bot.model.failed.get() {
            bail!("the model server stopped answering part-way through");
        }
    }
    (results.first_answer_median_ms, results.first_answer_p95_ms) = spread(&mut first);
    (results.full_reply_median_ms, results.full_reply_p95_ms) = spread(&mut full);
    results.personality = personality(&config).await?;

    println!("Model: {label}");
    println!("  Right tool calls:   {}/{}", results.tools_correct, results.tools_total);
    println!("  Right time/result:  {}/{}", results.outcomes_correct, results.outcomes_total);
    println!("  Untuned messages:   {}/{} fully right", results.fresh_correct, results.fresh_total);
    println!(
        "  Understanding:      {} ms typical, {} ms slow",
        results.first_answer_median_ms, results.first_answer_p95_ms
    );
    println!(
        "  Full reply:         {} ms typical, {} ms slow",
        results.full_reply_median_ms, results.full_reply_p95_ms
    );
    for mistake in &results.mistakes {
        println!("  - {mistake}");
    }
    fs::create_dir_all("results")?;
    fs::write(format!("results/{label}.json"), serde_json::to_string_pretty(&results)?)?;
    Ok(())
}

/// One conversation that should get steadily more annoyed, then turn kind.
async fn personality(config: &Config) -> Result<Vec<(String, String)>> {
    let bot = new_bot(config, false)?;
    let start = bot.clock.now();
    let sent = || bot.messenger.0.borrow().len();
    let since = |from: usize| bot.messenger.0.borrow()[from..].join("\n");
    bot.store.create(
        1,
        &Reminder { text: "revise chemistry".into(), next_at: Some(start), ..Default::default() },
    )?;
    let mut chat = Vec::new();
    bot.tick().await?;
    chat.push(("(the reminder is due)".to_owned(), since(0)));
    for line in ["I'm too lazy", "can't be bothered, honestly", "meh, don't feel like it"] {
        chat.push((line.to_owned(), say(&bot, line).await));
    }
    bot.clock.0.set(start + SignedDuration::from_mins(20));
    let before = sent();
    bot.tick().await?;
    chat.push(("(ignored for 20 minutes)".to_owned(), since(before)));
    for line in [
        "I'm busy with dinner, remind me later",
        "ok fine, finished it",
        "I've had an awful day and feel really low",
    ] {
        chat.push((line.to_owned(), say(&bot, line).await));
    }
    Ok(chat)
}

fn spread(times: &mut [u128]) -> (u128, u128) {
    times.sort_unstable();
    let at = |percent: usize| times.get(times.len().saturating_sub(1) * percent / 100).copied().unwrap_or(0);
    (at(50), at(95))
}

fn blind(a: &str, b: &str) -> Result<()> {
    let load = |label: &str| -> Result<Results> {
        let text = fs::read_to_string(format!("results/{label}.json"))
            .with_context(|| format!("run `eval run {label}` first"))?;
        Ok(serde_json::from_str(&text)?)
    };
    // The standard library's random hash seed is enough for a coin toss.
    let swap = RandomState::new().build_hasher().finish() % 2 == 1;
    let (one, two) = if swap { (b, a) } else { (a, b) };
    let (first, second) = (load(one)?, load(two)?);
    let mut page = String::from(
        "# Which bot has the better personality?\n\nRate each out of 5, then open blind-key.txt.\n",
    );
    for ((said, x), (_, y)) in first.personality.iter().zip(&second.personality) {
        page += &format!("\n## {said}\n\n**Bot 1:** {x}\n\n**Bot 2:** {y}\n");
    }
    fs::write("results/blind.md", page)?;
    fs::write("results/blind-key.txt", format!("Bot 1 is {one}\nBot 2 is {two}\n"))?;
    println!("Wrote results/blind.md. The answers are in results/blind-key.txt.");
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["run", label] => run(label).await,
        ["blind", a, b] => blind(a, b),
        _ => bail!("usage: eval run LABEL | eval blind LABEL LABEL"),
    }
}
