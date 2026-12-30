//! Time, as far as a computer's clock can be trusted. A clock can be wrong
//! for a while (an empty battery, a machine that has not reached a time
//! server yet) and is put right later, so a time that was written down may
//! lie ahead of now, and `now` itself may be a year off. Nothing here
//! reads a clock: the runners pass the time in.

use serde::{Deserialize, Serialize};

/// Two looks at the clock further apart than this, forward or back, count
/// as a jump: the clock was set, or the computer was off that long (which
/// looks the same).
pub const JUMP_MS: i64 = 24 * 3600 * 1000;

/// How far the clock runs on before a look is remembered as the last: the
/// state it is kept in is not written again at every look.
const LOOK_MS: i64 = 10 * 60 * 1000;

/// Why a rule that tells files by their dates does nothing for now.
pub const UNSTEADY: &str = "this computer's clock jumped by more than a day (or it was off that long): a rule that tells files by their dates waits until the clock has run steadily for a while";

/// Whether something done every `every` ms is due, last done at `last`. A
/// `last` ahead of now was written while the clock was wrong: due, or it
/// would wait until then.
pub fn due(last: i64, every: i64, now: i64) -> bool {
    last > now || now - last >= every
}

/// Whether a request made at `at` is still to be answered; `answered`: the
/// time of the last one that was. An answered one from ahead of now (whoever
/// asked had a wrong clock) does not silence every request until then.
pub fn asked_since(at: i64, answered: i64, now: i64) -> bool {
    at > answered || (answered > now && at != answered)
}

/// How a runner's clock has run, from one look at it to the next. Kept in
/// the runner's state, so it also spans the time the computer was off.
#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
pub struct Clock {
    /// The time at the last look, within [`LOOK_MS`] (0: none yet).
    #[serde(default)]
    pub last: i64,
    /// When it last jumped (0: never seen to).
    #[serde(default)]
    pub jumped: i64,
}

impl Clock {
    /// Look at the clock. Returns whether it jumped since the last look.
    pub fn look(&mut self, now: i64) -> bool {
        let jumped = self.last != 0 && self.last.abs_diff(now) > JUMP_MS as u64;
        if jumped {
            self.jumped = now;
        }
        if self.last.abs_diff(now) >= LOOK_MS as u64 {
            self.last = now;
        }
        jumped
    }

    /// Whether it has run steadily for `hold` ms since it last jumped: only
    /// then is the age of a file worth acting on.
    pub fn steady(&self, now: i64, hold: i64) -> bool {
        self.jumped == 0 || now - self.jumped >= hold
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: i64 = 3600 * 1000;
    const YEAR: i64 = 365 * 24 * HOUR;

    #[test]
    fn a_time_written_by_a_clock_that_was_ahead_does_not_hold_anything_up() {
        let now = 50 * YEAR;
        assert!(due(0, HOUR, now), "never done");
        assert!(due(now - HOUR, HOUR, now));
        assert!(!due(now - HOUR + 1, HOUR, now));
        assert!(due(now + YEAR, HOUR, now), "done next year: it is due");

        assert!(asked_since(now, now - 1, now));
        assert!(!asked_since(now - 1, now - 1, now), "answered");
        assert!(!asked_since(now - 2, now - 1, now), "an older one");
        // One from a clock a year ahead was answered: a new one with the
        // right time still counts, and the answered one does not repeat.
        assert!(asked_since(now, now + YEAR, now));
        assert!(!asked_since(now + YEAR, now + YEAR, now));
    }

    #[test]
    fn a_clock_that_jumped_must_run_steadily_again() {
        let mut c = Clock::default();
        let now = 50 * YEAR;
        assert!(!c.look(now), "nothing to compare the first look with");
        assert!(c.steady(now, HOUR));
        assert!(!c.look(now + HOUR));
        assert!(c.steady(now + HOUR, HOUR));
        // A year ahead: not steady, until it has run on for the hold time.
        let ahead = now + YEAR;
        assert!(c.look(ahead));
        assert!(!c.steady(ahead, HOUR));
        assert!(!c.look(ahead + HOUR / 2));
        assert!(!c.steady(ahead + HOUR / 2, HOUR));
        // Put right again: that is a jump too.
        assert!(c.look(now + HOUR));
        assert!(!c.steady(now + HOUR, HOUR));
        assert!(!c.look(now + 2 * HOUR));
        assert!(c.steady(now + 2 * HOUR, HOUR));
    }
}
