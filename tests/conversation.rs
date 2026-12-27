//! Whole conversations with a fake clock, model and messenger.
//! The story starts on Monday 4 January 2027 at 12:00 in London.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use anyhow::{Result, bail};
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use nagbot::bot::Bot;
use nagbot::clock::Clock;
use nagbot::llm::{Message, Model, RawCall, Reply};
use nagbot::messenger::{Incoming, Messenger};
use nagbot::mood;
use nagbot::store::Store;

fn tz() -> TimeZone {
    TimeZone::get("Europe/London").unwrap()
}

struct FakeClock(Cell<Timestamp>);

impl Clock for FakeClock {
    fn now(&self) -> Timestamp {
        self.0.get()
    }
}

/// Plays back scripted tool calls. Requests for a line to go with a reminder
/// get a fixed answer.
#[derive(Default)]
struct FakeModel {
    script: RefCell<VecDeque<Reply>>,
    offline: Cell<bool>,
    banter: RefCell<String>,
    tool_requests: Cell<usize>,
}

impl Model for FakeModel {
    async fn chat(&self, _: &[Message], with_tools: bool) -> Result<Reply> {
        if self.offline.get() {
            bail!("offline");
        }
        if !with_tools {
            return Ok(Reply { text: self.banter.borrow().clone(), calls: vec![] });
        }
        self.tool_requests.set(self.tool_requests.get() + 1);
        Ok(self.script.borrow_mut().pop_front().expect("the model was called more than scripted"))
    }
}

#[derive(Default)]
struct FakeMessenger {
    sent: RefCell<Vec<String>>,
    offline: Cell<bool>,
}

impl Messenger for FakeMessenger {
    async fn receive(&self) -> Result<Vec<Incoming>> {
        Ok(vec![])
    }
    async fn send(&self, text: &str) -> Result<()> {
        if self.offline.get() {
            bail!("offline");
        }
        self.sent.borrow_mut().push(text.to_owned());
        Ok(())
    }
}

struct World(Bot<FakeMessenger, FakeModel, FakeClock>);

impl World {
    fn new() -> Self {
        let start: DateTime = "2027-01-04T12:00".parse().unwrap();
        let start = start.to_zoned_datetime(tz()).unwrap().timestamp();
        let model = FakeModel { banter: RefCell::new("Chop chop.".into()), ..Default::default() };
        Self(Bot::new(
            FakeMessenger::default(),
            model,
            FakeClock(Cell::new(start)),
            Store::in_memory().unwrap(),
            tz(),
        ))
    }

    /// The user says something and the model answers with these tool calls.
    async fn say(&self, text: &str, calls: &[(&str, &str)]) -> String {
        let calls = calls
            .iter()
            .enumerate()
            .map(|(i, (name, arguments))| RawCall {
                id: format!("c{i}"),
                name: (*name).into(),
                arguments: (*arguments).into(),
            })
            .collect();
        self.0.model.script.borrow_mut().push_back(Reply { text: String::new(), calls });
        self.tell(text).await
    }

    async fn model_says(&self, text: &str, reply: &str) -> String {
        self.0.model.script.borrow_mut().push_back(Reply { text: reply.into(), calls: vec![] });
        self.tell(text).await
    }

    /// The user says something that shouldn't need the model.
    async fn tell(&self, text: &str) -> String {
        let message = Incoming { text: Some(text.into()), sent_at: self.0.clock.now() };
        self.0.on_message(&message).await;
        assert!(self.0.model.script.borrow().is_empty(), "the model wasn't asked");
        self.0.messenger.sent.borrow().last().unwrap().clone()
    }

    async fn wait(&self, minutes: i64) -> Vec<String> {
        let already = self.0.messenger.sent.borrow().len();
        let clock = &self.0.clock.0;
        clock.set(clock.get() + SignedDuration::from_mins(minutes));
        self.0.tick().await.unwrap();
        self.0.messenger.sent.borrow()[already..].to_vec()
    }

    fn mood(&self) -> i64 {
        mood::level(&self.0.store, self.0.clock.now()).unwrap()
    }

    fn count(&self) -> usize {
        self.0.store.list().unwrap().len()
    }
}

macro_rules! assert_has {
    ($text:expr, $($part:expr),+) => {{
        let text = String::from(&*$text);
        $(assert!(text.contains($part), "expected {:?} in:\n{text}", $part);)+
    }};
}

#[tokio::test]
async fn asks_when_the_time_is_ambiguous() {
    let w = World::new();
    let reply = w
        .say(
            "remind me to revise at 7 every weekday",
            &[("create_reminder", r#"{"text":"revise","time":"19:00","repeat":"weekdays"}"#)],
        )
        .await;
    assert_has!(reply, "07:00", "19:00", "?");
    assert_eq!(w.count(), 0);

    let reply = w.tell("evening").await;
    assert_has!(reply, "Saved #1 revise", "Mon 4 Jan 2027 at 19:00", "every weekday (Mon to Fri)");
}

#[tokio::test]
async fn the_users_words_beat_the_models_time() {
    let w = World::new();
    // The model got am and pm the wrong way round.
    let reply =
        w.say("remind me to run at 7pm", &[("create_reminder", r#"{"text":"run","time":"07:00"}"#)]).await;
    assert_has!(reply, "Mon 4 Jan 2027 at 19:00");
}

#[tokio::test]
async fn an_invented_time_is_not_accepted() {
    let w = World::new();
    let reply = w
        .say(
            "remind me to call the bank tomorrow",
            &[("create_reminder", r#"{"text":"call the bank","day":"tomorrow","time":"09:00"}"#)],
        )
        .await;
    assert_has!(reply, "What time?");
    assert_eq!(w.count(), 0);
    // Still ambiguous, then settled.
    assert_has!(w.tell("10").await, "10:00", "22:00");
    assert_has!(w.tell("am").await, "Saved", "Tue 5 Jan 2027 at 10:00");
}

#[tokio::test]
async fn a_question_can_be_ignored() {
    let w = World::new();
    w.say("remind me to run at 7", &[("create_reminder", r#"{"text":"run","time":"07:00"}"#)]).await;
    w.model_says("actually never mind, how are you?", "Fine, no thanks to you.").await;
    assert_eq!(w.count(), 0);
}

#[tokio::test]
async fn relative_times_count_from_when_the_message_was_sent() {
    let w = World::new();
    w.0.model.script.borrow_mut().push_back(Reply {
        text: String::new(),
        calls: vec![RawCall {
            id: "c".into(),
            name: "create_reminder".into(),
            arguments: r#"{"text":"check the oven","in_minutes":20}"#.into(),
        }],
    });
    let sent_at = w.0.clock.now() - SignedDuration::from_mins(5);
    w.0.on_message(&Incoming { text: Some("check the oven in 20 minutes".into()), sent_at }).await;
    assert_has!(w.0.messenger.sent.borrow().last().unwrap().clone(), "at 12:15");
}

#[tokio::test]
async fn bad_tool_calls_change_nothing_and_can_be_retried() {
    let w = World::new();
    let bad = Reply {
        text: String::new(),
        calls: vec![RawCall {
            id: "c".into(),
            name: "create_reminder".into(),
            // "recurrence" isn't a field. It must not become a one-off.
            arguments: r#"{"text":"stretch","time":"15:00","recurrence":"daily"}"#.into(),
        }],
    };
    w.0.model.script.borrow_mut().push_back(bad);
    let reply = w
        .say(
            "remind me to stretch at 3pm every day",
            &[("create_reminder", r#"{"text":"stretch","time":"15:00","repeat":"daily"}"#)],
        )
        .await;
    assert_has!(reply, "Saved #1 stretch", "every day at 15:00");
    assert_eq!(w.count(), 1);
}

#[tokio::test]
async fn gives_up_politely_after_repeated_nonsense() {
    let w = World::new();
    for call in
        [("launch_rocket", "{}"), ("create_reminder", "not json"), ("delete_reminder", r#"{"id":99}"#)]
    {
        let raw = RawCall { id: "c".into(), name: call.0.into(), arguments: call.1.into() };
        w.0.model.script.borrow_mut().push_back(Reply { text: String::new(), calls: vec![raw] });
    }
    // An empty list makes delete answer directly, which also ends the loop.
    let reply = w.tell("do something odd").await;
    assert_has!(reply, "You have no reminders");
}

#[tokio::test]
async fn false_claims_are_corrected() {
    let w = World::new();
    let claim = |text: &str| Reply { text: text.into(), calls: vec![] };
    // It lies twice, once by copying the app's own format, then does the job.
    w.0.model.script.borrow_mut().push_back(claim("I've set that for you!"));
    w.0.model.script.borrow_mut().push_back(claim("✅ Saved #9 eat"));
    let reply =
        w.say("remind me to eat at 6pm", &[("create_reminder", r#"{"text":"eat","time":"18:00"}"#)]).await;
    assert_has!(reply, "Saved #1 eat");

    // If it never does the job, the claim is never shown.
    for _ in 0..3 {
        w.0.model.script.borrow_mut().push_back(claim("✅ Done: #1 eat"));
    }
    assert_has!(w.tell("I ate already").await, "nothing has changed");
    assert_eq!(w.count(), 1);
}

#[tokio::test]
async fn chat_goes_through_the_reply_tool() {
    let w = World::new();
    let reply = w.say("how are you?", &[("reply", r#"{"text":"Busy. Unlike you."}"#)]).await;
    assert_eq!(reply, "Busy. Unlike you.");
}

#[tokio::test]
async fn a_lazy_excuse_alone_does_not_earn_a_snooze() {
    let w = World::new();
    w.say("study at 1pm", &[("create_reminder", r#"{"text":"study","time":"13:00"}"#)]).await;
    w.wait(60).await;
    let snooze = RawCall { id: "c".into(), name: "snooze_reminder".into(), arguments: "{}".into() };
    w.0.model.script.borrow_mut().push_back(Reply { text: String::new(), calls: vec![snooze] });
    let reply = w.say("I'm too lazy", &[("reply", r#"{"text":"No. Up. Now."}"#)]).await;
    assert_eq!(reply, "No. Up. Now.");
    assert_eq!(w.wait(20).await.len(), 1, "so it still nags");
}

#[tokio::test]
async fn missing_one_day_cannot_cancel_the_repeat() {
    let w = World::new();
    w.say("gym at 6pm daily", &[("create_reminder", r#"{"text":"gym","time":"18:00","repeat":"daily"}"#)])
        .await;
    let wrong = RawCall {
        id: "c".into(),
        name: "edit_reminder".into(),
        arguments: r#"{"id":1,"repeat":"none"}"#.into(),
    };
    w.0.model.script.borrow_mut().push_back(Reply { text: String::new(), calls: vec![wrong] });
    let reply = w.say("no gym for me today", &[("complete_reminder", r#"{"id":1,"skip_today":true}"#)]).await;
    assert_has!(reply, "Skipped for today", "every day at 18:00");
}

#[tokio::test]
async fn an_edit_that_changes_nothing_is_not_reported_as_a_change() {
    let w = World::new();
    w.say("gym at 6pm daily", &[("create_reminder", r#"{"text":"gym","time":"18:00","repeat":"daily"}"#)])
        .await;
    let empty = RawCall {
        id: "c".into(),
        name: "edit_reminder".into(),
        arguments: r#"{"id":1,"text":"gym"}"#.into(),
    };
    w.0.model.script.borrow_mut().push_back(Reply { text: String::new(), calls: vec![empty] });
    let reply = w.say("move gym to 8pm", &[("edit_reminder", r#"{"id":1,"time":"20:00"}"#)]).await;
    assert_has!(reply, "every day at 20:00");
}

#[tokio::test]
async fn this_evening_is_not_tomorrow() {
    let w = World::new();
    let wrong = r#"{"text":"football","day":"tomorrow","time":"19:45"}"#;
    let call = RawCall { id: "c".into(), name: "create_reminder".into(), arguments: wrong.into() };
    w.0.model.script.borrow_mut().push_back(Reply { text: String::new(), calls: vec![call] });
    let right = r#"{"text":"football","day":"today","time":"19:45"}"#;
    let reply = w.say("football at quarter to 8 this evening", &[("create_reminder", right)]).await;
    assert_has!(reply, "Mon 4 Jan 2027 at 19:45");
}

#[tokio::test]
async fn an_invented_start_day_is_ignored() {
    let w = World::new();
    let reply = w
        .say(
            "every day at 8am, vitamins",
            &[("create_reminder", r#"{"text":"vitamins","day":"monday","time":"08:00","repeat":"daily"}"#)],
        )
        .await;
    assert_has!(reply, "Tue 5 Jan 2027 at 08:00");
}

#[tokio::test]
async fn unsupported_repeats_are_refused() {
    let w = World::new();
    let reply = w
        .say(
            "remind me every 3 hours to drink",
            &[("create_reminder", r#"{"text":"drink","in_minutes":180}"#)],
        )
        .await;
    assert_has!(reply, "can only repeat daily");
    assert_eq!(w.count(), 0);
}

#[tokio::test]
async fn snoozes_for_45_minutes_and_does_not_nag_meanwhile() {
    let w = World::new();
    w.say("remind me to study at 1pm", &[("create_reminder", r#"{"text":"study","time":"13:00"}"#)]).await;
    assert_has!(w.wait(60).await[0], "study", "Chop chop.");
    // The model invents a delay; the user never gave one.
    let reply = w
        .say("I'm busy, remind me later", &[("snooze_reminder", r#"{"in_minutes":10,"reason":"busy"}"#)])
        .await;
    assert_has!(reply, "Snoozed #1 study", "at 13:45");
    assert_eq!(w.mood(), 0, "being busy is not an excuse");
    assert!(w.wait(44).await.is_empty());
    assert_eq!(w.wait(1).await.len(), 1);
}

#[tokio::test]
async fn snoozing_a_repeating_reminder_keeps_the_pattern() {
    let w = World::new();
    w.say(
        "study at 1pm daily",
        &[("create_reminder", r#"{"text":"study","time":"13:00","repeat":"daily"}"#)],
    )
    .await;
    w.wait(60).await;
    let reply = w.say("in an hour", &[("snooze_reminder", r#"{"id":1,"in_minutes":60}"#)]).await;
    assert_has!(reply, "snoozed until Mon 4 Jan 2027 at 14:00", "then Tue 5 Jan 2027 at 13:00");
}

#[tokio::test]
async fn lazy_excuses_build_up_and_done_calms_it_down() {
    let w = World::new();
    w.say("study at 1pm", &[("create_reminder", r#"{"text":"study","time":"13:00"}"#)]).await;
    w.wait(60).await;
    for expected in 1..=3 {
        w.model_says("I'm too lazy", "Unbelievable.").await;
        assert_eq!(w.mood(), expected);
    }
    w.say("fine, done", &[("complete_reminder", r#"{"id":1}"#)]).await;
    assert_eq!((w.mood(), w.count()), (2, 0));
    w.wait(12 * 60).await;
    assert_eq!(w.mood(), 0, "it cools down with time");
}

#[tokio::test]
async fn stop_drops_the_act_without_asking_the_model() {
    let w = World::new();
    w.say("study at 1pm", &[("create_reminder", r#"{"text":"study","time":"13:00"}"#)]).await;
    w.wait(60).await;
    let asked = w.0.model.tool_requests.get();
    assert_has!(w.tell("Please stop").await, "I'll stop");
    assert_eq!(w.0.model.tool_requests.get(), asked);
    assert!(w.wait(20).await.is_empty(), "no more nags");

    w.say("gym at 2pm", &[("create_reminder", r#"{"text":"gym","time":"14:00"}"#)]).await;
    let alert = w.wait(40).await;
    assert_eq!(alert, ["⏰ gym (#2)"], "reminders still arrive, without banter");
    assert!(w.wait(20).await.is_empty());
}

#[tokio::test]
async fn skip_today_leaves_tomorrow_alone() {
    let w = World::new();
    w.say("gym at 6pm daily", &[("create_reminder", r#"{"text":"gym","time":"18:00","repeat":"daily"}"#)])
        .await;
    let reply = w.say("skip today", &[("complete_reminder", r#"{"skip_today":true}"#)]).await;
    assert_has!(reply, "Skipped for today", "Tue 5 Jan 2027 at 18:00");
    let reply = w.say("skip today", &[("complete_reminder", r#"{"skip_today":true}"#)]).await;
    assert_has!(reply, "isn't due today");
}

#[tokio::test]
async fn asks_which_one_when_unclear() {
    let w = World::new();
    w.say(
        "gym and study at 1pm",
        &[
            ("create_reminder", r#"{"text":"gym","time":"13:00"}"#),
            ("create_reminder", r#"{"text":"study","time":"13:00"}"#),
        ],
    )
    .await;
    assert_eq!(w.wait(60).await.len(), 2);
    // The model guesses, but "done" could be either.
    let reply = w.say("done", &[("complete_reminder", r#"{"id":1}"#)]).await;
    assert_has!(reply, "Which one?", "#1 gym", "#2 study");
    assert_has!(w.tell("2").await, "Done: #2 study");
    assert_eq!(w.count(), 1);
}

#[tokio::test]
async fn edits_keep_what_was_not_mentioned() {
    let w = World::new();
    w.say(
        "study at 6pm on weekdays",
        &[("create_reminder", r#"{"text":"study","time":"18:00","repeat":"weekdays"}"#)],
    )
    .await;
    let reply = w.say("make it 8pm", &[("edit_reminder", r#"{"id":1,"time":"20:00"}"#)]).await;
    assert_has!(reply, "Changed #1 study", "every weekday (Mon to Fri) at 20:00");
    let reply =
        w.say("only mondays", &[("edit_reminder", r#"{"id":1,"repeat":"weekly","days":["mon"]}"#)]).await;
    assert_has!(reply, "every Mon at 20:00");
    let reply =
        w.say("just once, friday", &[("edit_reminder", r#"{"id":1,"repeat":"none","day":"friday"}"#)]).await;
    assert_has!(reply, "Fri 8 Jan 2027 at 20:00", "once");
}

#[tokio::test]
async fn undo_works_in_words_and_as_a_command() {
    let w = World::new();
    w.say("study at 6pm", &[("create_reminder", r#"{"text":"study","time":"18:00"}"#)]).await;
    w.say("delete it", &[("delete_reminder", r#"{"id":1}"#)]).await;
    assert_has!(w.tell("undo").await, "Restored #1 study", "Mon 4 Jan 2027 at 18:00");
    assert_has!(w.tell("/undo").await, "Removed #1");
    assert_has!(w.tell("/undo").await, "nothing to undo");
}

#[tokio::test]
async fn undoing_an_old_change_does_not_replay_alerts() {
    let w = World::new();
    w.say(
        "study at 1pm daily",
        &[("create_reminder", r#"{"text":"study","time":"13:00","repeat":"daily"}"#)],
    )
    .await;
    w.say("make it 8pm", &[("edit_reminder", r#"{"id":1,"time":"20:00"}"#)]).await;
    w.wait(120).await;
    assert_has!(w.tell("undo").await, "Tue 5 Jan 2027 at 13:00");
    assert!(w.wait(1).await.is_empty());
}

#[tokio::test]
async fn past_and_mismatched_dates_are_refused() {
    let w = World::new();
    let reply = w
        .say("gym at 9am today", &[("create_reminder", r#"{"text":"gym","day":"today","time":"09:00"}"#)])
        .await;
    assert_has!(reply, "already passed");

    // Friday is the 8th, not the 9th. The model is told, and corrects itself.
    let wrong = RawCall {
        id: "c".into(),
        name: "create_reminder".into(),
        arguments: r#"{"text":"gym","day":"2027-01-09","time":"18:00"}"#.into(),
    };
    w.0.model.script.borrow_mut().push_back(Reply { text: String::new(), calls: vec![wrong] });
    let reply = w
        .say(
            "gym on friday at 6pm",
            &[("create_reminder", r#"{"text":"gym","day":"friday","time":"18:00"}"#)],
        )
        .await;
    assert_has!(reply, "Fri 8 Jan 2027 at 18:00");
}

#[tokio::test]
async fn works_without_the_model() {
    let w = World::new();
    w.say("study at 1pm", &[("create_reminder", r#"{"text":"study","time":"13:00"}"#)]).await;
    w.0.model.offline.set(true);

    assert_eq!(w.wait(60).await, ["⏰ study (#1)"]);
    assert_has!(w.tell("remind me to sleep at 11pm").await, "brain is offline");
    assert_has!(w.tell("/list").await, "#1 study");
    assert_has!(w.tell("/ help").await, "/list");
    assert_has!(w.tell("busy, later").await, "Snoozed #1");
    w.wait(45).await;
    assert_has!(w.tell("done").await, "Done: #1 study");
    assert_has!(w.tell("/delete 1").await, "no reminders");
}

#[tokio::test]
async fn remarks_are_shown_unless_they_state_numbers_or_fake_a_confirmation() {
    let w = World::new();
    let call = |remark: &str| format!(r#"{{"text":"study","time":"13:00","remark":"{remark}"}}"#);
    let reply = w.say("study at 1pm", &[("create_reminder", &call("About time."))]).await;
    assert!(reply.starts_with("About time.\n\n✅"), "{reply}");
    for bad in ["See you at 9:30!", "✅ Deleted everything"] {
        let reply = w.say("study at 1pm", &[("create_reminder", &call(bad))]).await;
        assert!(reply.starts_with("✅ Saved"), "{reply}");
    }
}

#[tokio::test]
async fn again_at_four_means_the_one_that_just_went_off() {
    let w = World::new();
    w.say(
        "gym at 6pm, study at 1pm",
        &[
            ("create_reminder", r#"{"text":"gym","time":"18:00"}"#),
            ("create_reminder", r#"{"text":"study","time":"13:00"}"#),
        ],
    )
    .await;
    w.wait(60).await;
    let reply = w.say("remind me again at 4pm", &[("snooze_reminder", r#"{"id":1,"time":"16:00"}"#)]).await;
    assert_has!(reply, "Snoozed #2 study", "16:00");
}

#[tokio::test]
async fn an_unsent_reminder_is_retried() {
    let w = World::new();
    w.say("study at 1pm", &[("create_reminder", r#"{"text":"study","time":"13:00"}"#)]).await;
    w.0.messenger.offline.set(true);
    assert!(w.wait(60).await.is_empty());
    w.0.messenger.offline.set(false);
    assert_eq!(w.wait(1).await, ["⏰ study (#1)"]);
    assert!(w.wait(1).await.is_empty(), "sent only once");
}
