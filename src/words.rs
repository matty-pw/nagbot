//! Reads times and moods straight from the user's own words, without a model.
//!
//! This is the safety net: the model proposes a time, and these functions
//! check that the user really said it, and that it could only mean one thing.

use std::sync::LazyLock;

use jiff::civil::Time;
use regex::{Captures, Regex};

macro_rules! regex {
    ($pattern:expr) => {{
        static RE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new($pattern).expect("pattern is covered by tests"));
        &*RE
    }};
}

/// A clock time in a message. "at 7" has two readings; "at 7pm" has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mention {
    pub options: Vec<Time>,
}

/// Lower case, plain punctuation, and small numbers as digits.
fn normalise(text: &str) -> String {
    let text = text.to_lowercase().replace('’', "'");
    let text = regex!(r"\bgood (morning|afternoon|evening|night)\b").replace_all(&text, " ");
    let text = regex!(r"\b([ap])\.m\b\.?").replace_all(&text, "${1}m");
    let text = regex!(r"\s*\bo'?\s?clock\b").replace_all(&text, "");
    regex!(
        r"\b(one|two|three|four|five|six|seven|eight|nine|ten|eleven|twelve|fifteen|twenty|thirty|forty)\b"
    )
    .replace_all(&text, |c: &Captures| match &c[1] {
        "one" => "1",
        "two" => "2",
        "three" => "3",
        "four" => "4",
        "five" => "5",
        "six" => "6",
        "seven" => "7",
        "eight" => "8",
        "nine" => "9",
        "ten" => "10",
        "eleven" => "11",
        "twelve" => "12",
        "fifteen" => "15",
        "twenty" => "20",
        "thirty" => "30",
        _ => "40",
    })
    .into_owned()
}

#[derive(Clone, Copy, PartialEq)]
enum Half {
    Am,
    Pm,
}

/// Looks for "morning", "evening" and so on. Conflicting hints cancel out.
fn half_of_day(text: &str, hour: i8) -> Option<Half> {
    let mut found = None;
    for word in regex!(r"\b(am|pm|mornings?|afternoons?|evenings?|tonight|nights?)\b").find_iter(text) {
        let half = match word.as_str() {
            "am" | "morning" | "mornings" => Half::Am,
            "night" | "nights" | "tonight" if !(5..=11).contains(&hour) => Half::Am,
            _ => Half::Pm,
        };
        if found.is_some_and(|f| f != half) {
            return None;
        }
        found = Some(half);
    }
    found
}

/// Hour, minute, stated am or pm, and whether it is a 24-hour time.
type Reading = (i8, i8, Option<Half>, bool);

fn window(text: &str, start: usize, end: usize) -> &str {
    text.get(start.min(text.len())..end.min(text.len())).unwrap_or("")
}

/// Every clock time in the message, in no particular order.
pub fn clock_mentions(message: &str) -> Vec<Mention> {
    let mut text = normalise(message);
    let mut found = Vec::new();

    // Each step blanks out what it matched, so "half past 7" isn't also "7".
    let mut step = |pattern: &Regex, read: &dyn Fn(&Captures) -> Option<Reading>| {
        let mut blank = Vec::new();
        for caps in pattern.captures_iter(&text) {
            let Some((hour, minute, stated, is_24h)) = read(&caps) else {
                continue;
            };
            let Some(span) = caps.get(0) else { continue };
            // Hints next to the time beat hints elsewhere in the message.
            let half = stated
                .or_else(|| half_of_day(window(&text, span.end(), span.end() + 18), hour))
                .or_else(|| half_of_day(&text, hour));
            if let Some(options) = readings(hour, minute, half, is_24h) {
                found.push(Mention { options });
                blank.push(span.range());
            }
        }
        for range in blank {
            let spaces = " ".repeat(range.len());
            text.replace_range(range, &spaces);
        }
    };

    // "quarter past 5", "20 to 8". Not "from 5 to 7", which is a range.
    step(
        regex!(
            r"\b(from )?(?:a )?(half|quarter|5|10|20|25)(?: min(?:ute)?s?)? (past|to) (\d{1,2})\s*(am|pm)?\b"
        ),
        &|c| {
            if c.get(1).is_some() {
                return None;
            }
            let minutes: i8 = match &c[2] {
                "half" => 30,
                "quarter" => 15,
                n => n.parse().ok()?,
            };
            let hour: i8 = c[4].parse().ok().filter(|h| (1..=12).contains(h))?;
            let half = stated_half(c.get(5).map(|m| m.as_str()));
            if &c[3] == "past" {
                Some((hour, minutes, half, false))
            } else {
                Some((if hour == 1 { 12 } else { hour - 1 }, 60 - minutes, half, false))
            }
        },
    );
    // British "half 7" means 7:30.
    step(regex!(r"\bhalf (\d{1,2})\s*(am|pm)?\b"), &|c| {
        Some((c[1].parse().ok()?, 30, stated_half(c.get(2).map(|m| m.as_str())), false))
    });
    step(regex!(r"\b(\d{1,2})[:.](\d{2})\s*(am|pm)?\b"), &|c| {
        let half = stated_half(c.get(3).map(|m| m.as_str()));
        Some((c[1].parse().ok()?, c[2].parse().ok()?, half, c[1].starts_with('0')))
    });
    step(regex!(r"\b(\d{1,2})\s*(am|pm)\b"), &|c| {
        Some((c[1].parse().ok()?, 0, stated_half(Some(&c[2])), false))
    });
    step(regex!(r"\b(noon|midday|midnight)\b"), &|c| {
        Some((if &c[1] == "midnight" { 0 } else { 12 }, 0, None, true))
    });
    step(regex!(r"\b(?:at|by|for|until|till|to|from)\s+([01]\d|2[0-3])([0-5]\d)\b"), &|c| {
        Some((c[1].parse().ok()?, c[2].parse().ok()?, None, true))
    });
    // A bare number counts only after a word like "at", or on its own, and not
    // when it is really a date, a duration or a quantity.
    step(
        regex!(
            r"(?:^|@|\b(?:at|by|for|around|about|until|till|to|from|before|after|today|tomorrow|tonight|weekdays?|[a-z]+day)\s)\s*(\d{1,2})(ish)?\b(\s*[a-z%]+)?"
        ),
        &|c| {
            let next = c.get(3).map_or("", |m| m.as_str().trim());
            let is_quantity = regex!(
                r"^(st|nd|rd|th|%|x|times?|m|mins?|minutes?|h|hrs?|hours?|days?|weeks?|months?|years?|jan\w*|feb\w*|mar\w*|apr\w*|may|june?|july?|aug\w*|sep\w*|oct\w*|nov\w*|dec\w*)$"
            )
            .is_match(next);
            let alone = c.get(0)?.start() == 0 && c.get(0)?.as_str().starts_with(char::is_numeric);
            if is_quantity || (alone && !next.is_empty()) {
                return None;
            }
            Some((c[1].parse().ok()?, 0, None, c[1].starts_with('0')))
        },
    );
    found
}

fn stated_half(text: Option<&str>) -> Option<Half> {
    match text? {
        "am" => Some(Half::Am),
        _ => Some(Half::Pm),
    }
}

fn readings(hour: i8, minute: i8, half: Option<Half>, is_24h: bool) -> Option<Vec<Time>> {
    let time = |h| Time::new(h, minute, 0, 0).ok();
    if is_24h || hour == 0 || hour > 12 {
        return Some(vec![time(hour)?]);
    }
    let am = time(hour % 12)?;
    let pm = time(hour % 12 + 12)?;
    Some(match half {
        Some(Half::Am) => vec![am],
        Some(Half::Pm) => vec![pm],
        None => vec![am, pm],
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Check {
    /// The user said this, and it can only mean one time.
    Clear(Time),
    /// The user said this, but it could be morning or evening.
    Ambiguous(Time, Time),
    /// The user never said this time.
    NotSaid,
}

/// Compares the model's time with what the user wrote.
pub fn check_time(proposed: Time, message: &str) -> Check {
    let same_clock_face = |t: &Time| t.minute() == proposed.minute() && t.hour() % 12 == proposed.hour() % 12;
    let mut ambiguous = None;
    for mention in clock_mentions(message) {
        match mention.options.as_slice() {
            [only] if same_clock_face(only) => return Check::Clear(*only),
            [am, pm] if same_clock_face(am) => ambiguous = Some((*am, *pm)),
            _ => {}
        }
    }
    ambiguous.map_or(Check::NotSaid, |(am, pm)| Check::Ambiguous(am, pm))
}

/// Durations in the message, in minutes: "an hour and a half" is 90.
pub fn durations(message: &str) -> Vec<i64> {
    let text = normalise(message);
    regex!(
        r"\b(\d+(?:\.\d+)?|half an?|a couple of|couple of|an?)\s*(minutes?|mins?|m|hours?|hrs?|h|days?|weeks?)(?:\s*(?:and )?(?:(a half)|(\d+)\s*(?:minutes?|mins?|m)?))?\b"
    )
    .captures_iter(&text)
    .filter_map(|c| {
        let amount: f64 = match &c[1] {
            "a" | "an" => 1.0,
            "half a" | "half an" => 0.5,
            "a couple of" | "couple of" => 2.0,
            n => n.parse().ok()?,
        };
        let unit = match c[2].chars().next()? {
            'm' => 1.0,
            'h' => 60.0,
            'd' => 1440.0,
            _ => 10080.0,
        };
        let half = if c.get(3).is_some() { unit / 2.0 } else { 0.0 };
        // "1h30" and "1 hour 30 minutes"
        let extra: f64 = match c.get(4) {
            Some(n) if unit == 60.0 => n.as_str().parse().ok()?,
            _ => 0.0,
        };
        Some((amount * unit + half + extra).round() as i64)
    })
    .filter(|minutes| *minutes > 0)
    .collect()
}

pub fn word_count(message: &str) -> usize {
    message.split_whitespace().count()
}

/// Answers to "morning or evening?".
pub fn pick_half(message: &str, am: Time, pm: Time) -> Option<Time> {
    let text = normalise(message);
    match half_of_day(&text, 7) {
        Some(Half::Am) => Some(am),
        Some(Half::Pm) => Some(pm),
        None => clock_mentions(&text).into_iter().find_map(|m| match m.options.as_slice() {
            [only] if *only == am || *only == pm => Some(*only),
            _ => None,
        }),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Excuse {
    Busy,
    Lazy,
}

/// Obvious excuses. Subtler ones are left to the model's `reason` field.
pub fn excuse(message: &str) -> Option<Excuse> {
    let text = message.to_lowercase().replace('’', "'");
    let text = text.trim_end_matches(|c: char| !c.is_alphanumeric());
    let negated = regex!(r"\b(not|isn't|wasn't) (being |just )?(lazy|busy)\b").is_match(text);
    if negated {
        None
    } else if regex!(
        r"\b(lazy|cba|can'?t be (bothered|arsed|asked)|cannot be bothered|don'?t feel like|(not|no longer) in the mood|don'?t (really )?(want|wanna)( to)?$|cannot be arsed|meh)\b"
    )
    .is_match(text)
    {
        Some(Excuse::Lazy)
    } else if regex!(r"\b(busy|in a meeting|at work|driving|in class|in a lecture|on a call|swamped)\b")
        .is_match(text)
    {
        Some(Excuse::Busy)
    } else {
        None
    }
}

/// True if the user wants the act dropped. Handled in code so that it always
/// works, whatever the model is doing.
pub fn wants_peace(message: &str) -> bool {
    let text = message.to_lowercase().replace('’', "'");
    let text = text.trim().trim_matches(|c: char| !c.is_alphanumeric());
    let whole = regex!(
        r"^(please |ok |okay |just |can you )*(stop|stop it|stop that|enough|that's enough|give it a rest|shut up|pack it in)( now)?( please| pls)?$"
    );
    let phrase = regex!(
        r"\b(back off|leave me alone|stop (nagging|bothering|pestering|messaging|hassling|shouting at|being (so )?(mean|rude|horrible|annoying|harsh))|drop the (act|attitude)|not (funny|in the mood for (this|you)))\b"
    );
    // "Remind me to stop nagging my brother" is a reminder, not a complaint.
    whole.is_match(text) || (phrase.is_match(text) && !text.contains("remind"))
}

pub fn is_undo(message: &str) -> bool {
    let text = message.to_lowercase();
    regex!(r"^\W*(please )?undo( that| it| this)?( please)?\W*$").is_match(&text)
}

/// "delete 3", "#3" or "3" as an answer to "which one?".
pub fn bare_number(message: &str) -> Option<i64> {
    regex!(r"^\s*(?:the |number )*#?(\d{1,9})[.!]?\s*$").captures(message)?.get(1)?.as_str().parse().ok()
}

/// Whether the message shares a meaningful word with a reminder's text.
pub fn mentions_text(message: &str, reminder: &str) -> bool {
    const FILLER: [&str; 12] =
        ["the", "and", "for", "with", "that", "this", "done", "remind", "reminder", "today", "have", "just"];
    // The first four letters are enough to match "revise" with "revising".
    let stems = |s: &str| -> Vec<String> {
        s.to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 3 && !FILLER.contains(w))
            .map(|w| w.chars().take(4).collect())
            .collect()
    };
    let said = stems(message);
    stems(reminder).iter().any(|w| said.contains(w))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::time;

    fn said(message: &str) -> Vec<Vec<String>> {
        clock_mentions(message)
            .iter()
            .map(|m| m.options.iter().map(|t| t.strftime("%H:%M").to_string()).collect())
            .collect()
    }

    #[test]
    fn bare_hours_are_ambiguous() {
        for message in [
            "remind me to revise at 7 every weekday",
            "remind me at seven",
            "tomorrow 7",
            "at 7ish",
            "at 7 o'clock",
            "7",
            "good morning! remind me to run at 7",
            "change it to 7",
        ] {
            assert_eq!(said(message), [["07:00", "19:00"]], "{message}");
        }
        assert_eq!(said("at 7:30"), [["07:30", "19:30"]]);
        assert_eq!(said("half 7"), [["07:30", "19:30"]]);
        assert_eq!(said("quarter to 8"), [["07:45", "19:45"]]);
        assert_eq!(said("at twelve"), [["00:00", "12:00"]]);
    }

    #[test]
    fn clear_times_have_one_reading() {
        for (message, expected) in [
            ("at 7pm", "19:00"),
            ("at 7 p.m.", "19:00"),
            ("at 7 in the evening", "19:00"),
            ("tonight at 7", "19:00"),
            ("every morning at 7", "07:00"),
            ("at 19:00", "19:00"),
            ("at 07:00", "07:00"),
            ("at 1930", "19:30"),
            ("at half past six in the morning", "06:30"),
            ("quarter past 5pm", "17:15"),
            ("at noon", "12:00"),
            ("at midnight", "00:00"),
            ("tonight at 12", "00:00"),
            ("at 12pm", "12:00"),
            ("at 12am", "00:00"),
        ] {
            assert_eq!(said(message), [[expected]], "{message}");
        }
    }

    #[test]
    fn other_numbers_are_not_times() {
        for message in [
            "in 20 minutes",
            "for 2 hours",
            "on the 5th",
            "buy 7 eggs",
            "delete 3",
            "for 3 days",
            "by 5 march",
        ] {
            assert!(said(message).is_empty(), "{message}: {:?}", said(message));
        }
    }

    #[test]
    fn each_time_uses_its_own_hint() {
        assert_eq!(said("wake me at 7 in the morning and at 9 in the evening"), [["07:00"], ["21:00"]]);
    }

    #[test]
    fn checks_the_model_against_the_message() {
        let seven = time(19, 0, 0, 0);
        assert_eq!(check_time(seven, "at 7"), Check::Ambiguous(time(7, 0, 0, 0), seven));
        assert_eq!(check_time(time(7, 0, 0, 0), "7pm please"), Check::Clear(seven));
        assert_eq!(check_time(time(9, 0, 0, 0), "remind me tomorrow"), Check::NotSaid);
    }

    #[test]
    fn reads_durations() {
        for (message, expected) in [
            ("in 20 minutes", vec![20]),
            ("in 20 mins", vec![20]),
            ("in an hour", vec![60]),
            ("in an hour and a half", vec![90]),
            ("half an hour", vec![30]),
            ("in 1.5 hours", vec![90]),
            ("1h30", vec![90]),
            ("in 2 hours and 15 minutes", vec![135]),
            ("in two days", vec![2880]),
            ("at 7pm", vec![]),
        ] {
            assert_eq!(durations(message), expected, "{message}");
        }
    }

    #[test]
    fn tells_lazy_from_busy() {
        for message in ["I'm too lazy", "cba", "can’t be bothered", "I don't want to"] {
            assert_eq!(excuse(message), Some(Excuse::Lazy), "{message}");
        }
        assert_eq!(excuse("I'm busy, remind me later"), Some(Excuse::Busy));
        assert_eq!(excuse("I'm not being lazy"), None);
        assert_eq!(excuse("done"), None);
    }

    #[test]
    fn knows_when_to_back_off() {
        for message in ["stop", "Stop!", "please stop", "back off", "leave me alone", "ok stop nagging me"] {
            assert!(wants_peace(message), "{message}");
        }
        for message in
            ["remind me to stop at the shops", "remind me to back off the revs", "I'll stop by later"]
        {
            assert!(!wants_peace(message), "{message}");
        }
    }

    #[test]
    fn small_answers() {
        assert!(is_undo("undo that!") && !is_undo("remind me to undo the bolts"));
        assert_eq!(bare_number("#12"), Some(12));
        assert_eq!(bare_number("at 7"), None);
        assert!(mentions_text("finished revising", "revise chemistry"));
        assert!(!mentions_text("done", "revise chemistry"));
        assert_eq!(pick_half("evening", time(7, 0, 0, 0), time(19, 0, 0, 0)), Some(time(19, 0, 0, 0)));
    }
}
