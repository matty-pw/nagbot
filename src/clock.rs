//! Where "now" comes from. Everything takes a `Clock`, so tests can jump
//! forward by days without waiting.

use jiff::Timestamp;

pub trait Clock {
    fn now(&self) -> Timestamp;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        Timestamp::now()
    }
}
