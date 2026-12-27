//! Scheduling and storage, with times given as London wall-clock time.

use jiff::Timestamp;
use jiff::civil::{DateTime, time};
use jiff::tz::TimeZone;
use nagbot::schedule::{Event, Repeat, Rule, due};
use nagbot::store::{Reminder, Store};

fn tz() -> TimeZone {
    TimeZone::get("Europe/London").unwrap()
}

fn at(local: &str) -> Timestamp {
    let local: DateTime = local.parse().unwrap();
    local.to_zoned_datetime(tz()).unwrap().timestamp()
}

fn utc(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn repeat(rule: Rule, hour: i8, minute: i8) -> Repeat {
    Repeat {
        rule,
        time: time(hour, minute, 0, 0),
    }
}

fn recurring(r: Repeat, next: &str) -> Reminder {
    Reminder {
        id: 1,
        text: "water the plants".into(),
        repeat: Some(r),
        next_at: Some(at(next)),
        ..Default::default()
    }
}

fn one_off(next: &str) -> Reminder {
    Reminder {
        id: 1,
        text: "post a letter".into(),
        next_at: Some(at(next)),
        ..Default::default()
    }
}

#[test]
fn daily_keeps_local_time_across_both_clock_changes() {
    let r = repeat(Rule::Daily, 19, 0);
    // Clocks go forward on 28 March 2027 and back on 31 October 2027.
    assert_eq!(
        r.next_after(at("2027-03-27T19:00"), &tz()),
        Some(utc("2027-03-28T18:00:00Z"))
    );
    assert_eq!(
        r.next_after(at("2027-10-30T19:00"), &tz()),
        Some(utc("2027-10-31T19:00:00Z"))
    );
}

#[test]
fn a_time_that_does_not_exist_moves_an_hour_later() {
    let r = repeat(Rule::Daily, 1, 30);
    let next = r.next_after(at("2027-03-27T12:00"), &tz()).unwrap();
    assert_eq!(next, at("2027-03-28T02:30"));
    assert_eq!(r.next_after(next, &tz()), Some(at("2027-03-29T01:30")));
}

#[test]
fn a_time_that_happens_twice_fires_once() {
    let r = repeat(Rule::Daily, 1, 30);
    let next = r.next_after(at("2027-10-30T12:00"), &tz()).unwrap();
    assert_eq!(next, utc("2027-10-31T00:30:00Z")); // the first 01:30
    assert_eq!(r.next_after(next, &tz()), Some(at("2027-11-01T01:30")));
}

#[test]
fn weekday_and_month_end_rules() {
    let weekdays = repeat(Rule::Weekly(vec![1, 2, 3, 4, 5]), 19, 0);
    // Friday evening rolls to Monday.
    assert_eq!(
        weekdays.next_after(at("2027-01-08T19:00"), &tz()),
        Some(at("2027-01-11T19:00"))
    );
    let monthly = repeat(Rule::Monthly(31), 9, 0);
    assert_eq!(
        monthly.next_after(at("2027-01-31T09:00"), &tz()),
        Some(at("2027-02-28T09:00"))
    );
    assert_eq!(
        monthly.next_after(at("2027-02-28T09:00"), &tz()),
        Some(at("2027-03-31T09:00"))
    );
    assert_eq!(
        repeat(Rule::Weekly(vec![]), 9, 0).next_after(at("2027-01-01T00:00"), &tz()),
        None
    );
}

#[test]
fn nothing_fires_early() {
    let r = one_off("2027-01-05T19:00");
    assert_eq!(due(&r, at("2027-01-05T18:59"), &tz(), true), None);
    let (event, after) = due(&r, at("2027-01-05T19:00"), &tz(), true).unwrap();
    assert_eq!(event, Event::Alert { late_since: None });
    assert!(after.waiting && after.next_at.is_none());
}

#[test]
fn a_missed_one_off_arrives_late_however_old() {
    let r = one_off("2027-01-05T19:00");
    let (event, _) = due(&r, at("2027-01-09T08:00"), &tz(), true).unwrap();
    assert_eq!(
        event,
        Event::Alert {
            late_since: Some(at("2027-01-05T19:00"))
        }
    );
}

#[test]
fn missed_recurring_reminders_send_one_catch_up() {
    let r = recurring(repeat(Rule::Daily, 9, 0), "2027-01-05T09:00");
    let (event, after) = due(&r, at("2027-01-08T10:00"), &tz(), true).unwrap();
    assert_eq!(
        event,
        Event::Alert {
            late_since: Some(at("2027-01-08T09:00"))
        }
    );
    assert_eq!(after.next_at, Some(at("2027-01-09T09:00")));
}

#[test]
fn stale_recurring_reminders_are_skipped() {
    let r = recurring(repeat(Rule::Daily, 9, 0), "2027-01-05T09:00");
    let (event, after) = due(&r, at("2027-01-08T22:00"), &tz(), true).unwrap();
    assert_eq!(event, Event::Quiet);
    assert!(!after.waiting);
    assert_eq!(after.next_at, Some(at("2027-01-09T09:00")));
}

#[test]
fn nags_twice_then_gives_up() {
    let r = one_off("2027-01-05T19:00");
    let (_, r) = due(&r, at("2027-01-05T19:00"), &tz(), true).unwrap();
    assert_eq!(due(&r, at("2027-01-05T19:19"), &tz(), true), None);
    let (event, r) = due(&r, at("2027-01-05T19:20"), &tz(), true).unwrap();
    assert_eq!(event, Event::Nag);
    let (event, r) = due(&r, at("2027-01-05T19:40"), &tz(), true).unwrap();
    assert_eq!(event, Event::Nag);
    assert!(r.waiting);
    assert_eq!(due(&r, at("2027-01-06T12:00"), &tz(), true), None);
}

#[test]
fn quiet_hours_drop_nags_but_not_reminders() {
    let r = one_off("2027-01-05T21:50");
    let (_, r) = due(&r, at("2027-01-05T21:50"), &tz(), true).unwrap();
    let (event, r) = due(&r, at("2027-01-05T22:10"), &tz(), true).unwrap();
    assert_eq!(event, Event::Quiet);
    assert_eq!(due(&r, at("2027-01-06T08:00"), &tz(), true), None);

    let late_night = one_off("2027-01-05T23:30");
    let (event, _) = due(&late_night, at("2027-01-05T23:30"), &tz(), true).unwrap();
    assert_eq!(event, Event::Alert { late_since: None });
}

#[test]
fn reminders_survive_a_restart() {
    let path = std::env::temp_dir().join(format!("nagbot-test-{}.db", std::process::id()));
    let path = path.to_str().unwrap();
    let new = recurring(repeat(Rule::Weekly(vec![1, 3]), 7, 30), "2027-01-06T07:30");
    let saved = Store::open(path).unwrap().create(1, &new).unwrap();

    let reopened = Store::open(path).unwrap();
    assert_eq!(reopened.list().unwrap(), vec![saved]);
    drop(reopened);
    for end in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{end}"));
    }
}

#[test]
fn undo_reverts_create_change_and_delete() {
    let store = Store::in_memory().unwrap();
    let made = store.create(1, &one_off("2027-01-05T19:00")).unwrap();
    let edited = Reminder {
        text: "post two letters".into(),
        ..made.clone()
    };
    store.change(2, &edited).unwrap();
    store.delete(3, made.id).unwrap();

    assert_eq!(store.undo(|_| {}).unwrap(), vec![(made.id, Some(edited))]);
    assert_eq!(
        store.undo(|_| {}).unwrap(),
        vec![(made.id, Some(made.clone()))]
    );
    assert_eq!(store.undo(|_| {}).unwrap(), vec![(made.id, None)]);
    assert!(store.undo(|_| {}).unwrap().is_empty());
}

#[test]
fn one_undo_reverts_everything_from_one_message() {
    let store = Store::in_memory().unwrap();
    store.create(7, &one_off("2027-01-05T19:00")).unwrap();
    store.create(7, &one_off("2027-01-06T19:00")).unwrap();
    assert_eq!(store.undo(|_| {}).unwrap().len(), 2);
    assert!(store.list().unwrap().is_empty());
}
