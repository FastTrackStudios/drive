//! When a link ends, and the times a list of links prints, on this
//! computer's clock.

use drive_spine::recur;

const MINUTE_S: i64 = 60;
pub(super) const DAY_S: i64 = 86_400;
pub(super) const HOUR_MS: i64 = 3_600_000;

/// Seconds east of UTC at a time (seconds since the epoch).
pub(super) type Zone = fn(i64) -> i64;

/// This computer's zone.
#[cfg(unix)]
pub(super) fn local_zone(at: i64) -> i64 {
    // SAFETY: a zeroed `tm` is a valid one, and localtime_r only reads the
    // time and writes the struct given.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&at, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff
}

#[cfg(not(unix))]
pub(super) fn local_zone(_at: i64) -> i64 {
    0
}

/// When a link stops working.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Until {
    #[default]
    Never,
    /// This many milliseconds after it is made.
    After(i64),
    /// With the end of this day (days since the epoch), where it is made.
    Day(i64),
}

impl Until {
    /// `12h`, `7d`, `2w`, `2027-01-31` or `never`.
    pub(crate) fn parse(s: &str) -> Result<Until, String> {
        let s = s.trim();
        if s == "never" {
            return Ok(Until::Never);
        }
        let units = [("h", HOUR_MS), ("d", 24 * HOUR_MS), ("w", 7 * 24 * HOUR_MS)];
        let after = units.into_iter().find_map(|(unit, ms)| {
            let n: i64 = s.strip_suffix(unit)?.parse().ok()?;
            n.checked_mul(ms).filter(|ms| *ms > 0)
        });
        if let Some(ms) = after {
            return Ok(Until::After(ms));
        }
        (s.len() == "2027-01-31".len())
            .then(|| recur::days(s))
            .flatten()
            .map(Until::Day)
            .ok_or_else(|| {
                format!("{s} is no end for a link: 12h, 7d, 2w, a date (2027-01-31) or never")
            })
    }

    /// In milliseconds since the epoch, as a link's record has it (0: never).
    pub(super) fn at(self, now: i64, zone: Zone) -> Result<i64, String> {
        let at = match self {
            Until::Never => return Ok(0),
            Until::After(ms) => now.saturating_add(ms),
            Until::Day(day) => day_ends(day, zone),
        };
        if at <= now {
            return Err("a link cannot end in the past".into());
        }
        Ok(at)
    }
}

/// A day's last millisecond in a zone.
fn day_ends(day: i64, zone: Zone) -> i64 {
    let midnight = (day + 1) * DAY_S;
    let near = midnight - zone(midnight);
    (midnight - zone(near)) * 1000 - 1
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `2 Dec 14:02`; with its year when that is not this one.
pub(super) fn stamp(ms: i64, now: i64, zone: Zone) -> String {
    let local = |ms: i64| {
        let s = ms.div_euclid(1000);
        s + zone(s)
    };
    let year = |s: i64| {
        recur::iso(s.div_euclid(DAY_S))
            .rsplitn(3, '-')
            .nth(2)
            .map(str::to_string)
    };
    let at = local(ms);
    let date = recur::iso(at.div_euclid(DAY_S));
    let mut parts = date.rsplitn(3, '-');
    let day = parts.next().unwrap_or("").trim_start_matches('0');
    let month = parts
        .next()
        .and_then(|m| m.parse::<usize>().ok())
        .and_then(|m| MONTHS.get(m.wrapping_sub(1)))
        .unwrap_or(&"?");
    let minutes = at.rem_euclid(DAY_S) / MINUTE_S;
    let time = format!("{:02}:{:02}", minutes / 60, minutes % 60);
    match year(at).filter(|y| year(local(now)).as_ref() != Some(y)) {
        Some(y) => format!("{day} {month} {y} {time}"),
        None => format!("{day} {month} {time}"),
    }
}
