//! The calendar: every app's events, by day.

use std::collections::{HashMap, HashSet};

use app_shell::ui::{Icon, IconView, MenuItem, Shell, icons, use_shell};
use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc};
use drive_spine::recur::{self, Freq, Rule};
use drive_spine::{self as spine, Event as Meeting};
use loro::LoroDoc;

use crate::browser::{app_label, safe_href};
use crate::common::undoable;
use crate::day::{NothingIn, TRASH, entered, menu_at, short};
use crate::host;

const REPEAT: Icon = Icon(&[
    "m17 2 4 4-4 4",
    "M3 11V9a4 4 0 0 1 4-4h14",
    "m7 22-4-4 4-4",
    "M21 13v2a4 4 0 0 1-4 4H3",
]);

/// Every time of a repeating event is laid out this many days ahead.
const NEAR: i64 = 84;
/// After that only its next one, if it has none sooner (once a year).
const FAR: i64 = 400;

// ── days and times ──────────────────────────────────────────────────────

fn today() -> String {
    let (month, day, year) = host::date_parts(host::now_ms());
    format!("{year:04}-{:02}-{day:02}", month + 1)
}

/// `Friday, Jan 2`; `None` when `date` is no date.
fn long_day(date: &str) -> Option<String> {
    const DAYS: [&str; 7] = [
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
    ];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let mut parts = date.splitn(3, '-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    let name = MONTHS.get(month.checked_sub(1)? as usize)?;
    if !(1..=31).contains(&day) {
        return None;
    }
    let weekday = DAYS[host::weekday(year, month, day)];
    Some(format!("{weekday}, {name} {day}"))
}

/// A day's heading, seen from `now`: what it is called, and its date when
/// the name isn't one (`Tomorrow`, `Wednesday, Dec 30`). A day most of a
/// year away has its year.
fn day_name(date: &str, now: &str) -> (String, String) {
    let Some(long) = long_day(date) else {
        return (date.to_string(), String::new());
    };
    let away = recur::days(date).zip(recur::days(now)).map(|(d, n)| d - n);
    match away {
        Some(-1) => ("Yesterday".into(), long),
        Some(0) => ("Today".into(), long),
        Some(1) => ("Tomorrow".into(), long),
        Some(far) if far.abs() > 300 => {
            let year = date.split('-').next().unwrap_or_default();
            (format!("{long}, {year}"), String::new())
        }
        _ => (long, String::new()),
    }
}

/// Minutes into the day of a time as people write it (`7:30 PM`, `7pm`,
/// `19:30`); `None` for `all day` and other words.
fn minutes(time: &str) -> Option<u32> {
    let time = time.trim().to_lowercase();
    let (clock, half) = if let Some(c) = time.strip_suffix("am") {
        (c.trim(), Some(0))
    } else if let Some(c) = time.strip_suffix("pm") {
        (c.trim(), Some(12))
    } else {
        (time.as_str(), None)
    };
    let mut parts = clock.split(':');
    let hour: u32 = parts.next()?.parse().ok()?;
    let minute: u32 = match parts.next() {
        Some(m) => m.parse().ok()?,
        None if half.is_some() => 0,
        None => return None,
    };
    let hour = match half {
        Some(half) if (1..=12).contains(&hour) => hour % 12 + half,
        None if hour < 24 => hour,
        _ => return None,
    };
    (minute < 60).then_some(hour * 60 + minute)
}

/// A time as the calendar keeps it (`7:00 PM`), from what a time field
/// gives (`19:00`) or a person typed; none is all day.
fn kept_time(typed: &str) -> String {
    let typed = typed.trim();
    match minutes(typed) {
        Some(m) => {
            let (hour, minute) = (m / 60, m % 60);
            let twelve = if hour % 12 == 0 { 12 } else { hour % 12 };
            let half = if hour < 12 { "AM" } else { "PM" };
            format!("{twelve}:{minute:02} {half}")
        }
        None if typed.is_empty() => "all day".to_string(),
        None => typed.to_string(),
    }
}

/// The kind of field a time is typed in. A browser has one for times (it
/// gives `19:00`); drawn natively, it is a line of text.
const TIME_FIELD: &str = if cfg!(feature = "native") {
    "text"
} else {
    "time"
};

fn first_time() -> String {
    if cfg!(feature = "native") {
        "7:00 PM".to_string()
    } else {
        "19:00".to_string()
    }
}

// ── repeating ───────────────────────────────────────────────────────────

/// How a new event repeats.
#[derive(Clone, Copy, PartialEq)]
enum Repeat {
    Once,
    Each(Freq),
}

impl Repeat {
    const CHOICES: [Repeat; 5] = [
        Repeat::Once,
        Repeat::Each(Freq::Daily),
        Repeat::Each(Freq::Weekly),
        Repeat::Each(Freq::Monthly),
        Repeat::Each(Freq::Yearly),
    ];

    fn words(self) -> String {
        match self {
            Repeat::Once => "Once".to_string(),
            Repeat::Each(freq) => every(freq, 1),
        }
    }

    /// The rule kept with an event that first happens on `date`: every
    /// week is on that date's weekday, every month on its day.
    fn rule(self, date: &str) -> String {
        match self {
            Repeat::Once => String::new(),
            Repeat::Each(Freq::Weekly) => recur::days(date)
                .map(|d| Rule::weekly(&[recur::weekday(d)]).to_string())
                .unwrap_or_default(),
            Repeat::Each(freq) => Rule {
                freq,
                interval: 1,
                ..Rule::default()
            }
            .to_string(),
        }
    }
}

/// `Every week`, `Every other month`, `Every 3 days`.
fn every(freq: Freq, interval: u32) -> String {
    let unit = match freq {
        Freq::Daily => "day",
        Freq::Weekly => "week",
        Freq::Monthly => "month",
        Freq::Yearly => "year",
    };
    match interval {
        0 | 1 => format!("Every {unit}"),
        2 => format!("Every other {unit}"),
        n => format!("Every {n} {unit}s"),
    }
}

// ── what is on ──────────────────────────────────────────────────────────

/// Every event from `from` on, by day and time: each time of the repeating
/// ones for a while ahead of `now`, then only the next of those that had
/// none yet, and the one-off events however far away.
fn agenda(doc: &LoroDoc, from: &str, now: &str) -> Vec<Meeting> {
    let Some(today) = recur::days(now) else {
        return Vec::new();
    };
    let (near, far) = (recur::iso(today + NEAR), recur::iso(today + FAR));
    let mut out = spine::calendar(doc, from, &near);
    let mut seen: HashSet<String> = out
        .iter()
        .filter(|e| e.date.as_str() >= now)
        .map(|e| e.series.clone())
        .collect();
    let later = spine::calendar(doc, &recur::iso(today + NEAR + 1), &far);
    out.extend(
        later
            .into_iter()
            .filter(|e| !e.is_generated() || seen.insert(e.series.clone())),
    );
    out.extend(
        spine::events(doc)
            .into_iter()
            .filter(|e| e.date > far)
            .map(first_of),
    );
    out.sort_by_cached_key(|e| (e.date.clone(), minutes(&e.time)));
    out
}

/// A repeating event as its first time, the way [`spine::calendar`] lays
/// them out; any other as it is.
fn first_of(e: Meeting) -> Meeting {
    if e.repeat.is_empty() {
        return e;
    }
    Meeting {
        id: spine::occurrence_id(&e.id, &e.date),
        series: e.id.clone(),
        occurrence: e.date.clone(),
        repeat: String::new(),
        except: Vec::new(),
        ..e
    }
}

/// The first day with something on it before `now`, if any.
fn first_day(events: &[Meeting], now: &str) -> Option<String> {
    events
        .iter()
        .filter(|e| e.repeat.is_empty() && !e.date.is_empty() && e.date.as_str() < now)
        .map(|e| e.date.clone())
        .min()
}

/// Add an event of this app's.
fn add_event(doc: &Doc, title: &str, date: &str, time: &str, repeat: Repeat) {
    doc.edit(|d| {
        let id = spine::new_id(d, "e");
        spine::put_event(
            d,
            &Meeting {
                id,
                title: title.to_string(),
                app: "drive".into(),
                date: date.to_string(),
                time: kept_time(time),
                repeat: repeat.rule(date),
                ..Meeting::default()
            },
        );
    });
}

/// Remove an event, or this one time of a repeating one; and an Undo.
fn remove(doc: &Doc, shell: Shell, e: &Meeting) {
    let (series, date) = (e.series.clone(), e.occurrence.clone());
    let all = spine::events(&doc.peek());
    // One time of a series is left out of it, also when an event of its
    // own stood for it (or the series would show in its place).
    let leave_out = all
        .iter()
        .any(|x| x.id == series && !x.except.contains(&date));
    // The event itself, unless it is only laid out from its series.
    let kept = all.into_iter().find(|x| x.id == e.id);
    doc.edit(|d| {
        if let Some(x) = &kept {
            spine::remove_event(d, &x.id);
        }
        if leave_out {
            spine::skip_occurrence(d, &series, &date, true);
        }
    });
    let words = format!("Removed: {}", short(&e.title));
    let doc = doc.clone();
    undoable(shell, words, move |()| {
        doc.edit(|d| {
            if let Some(x) = &kept {
                spine::put_event(d, x);
            }
            if leave_out {
                spine::skip_occurrence(d, &series, &date, false);
            }
        });
    });
}

/// Remove a repeating event, every time of it; and an Undo.
fn remove_all(doc: &Doc, shell: Shell, e: &Meeting) {
    let series = e.series.clone();
    let kept: Vec<Meeting> = spine::events(&doc.peek())
        .into_iter()
        .filter(|x| x.id == series || x.series == series)
        .collect();
    doc.edit(|d| spine::remove_series(d, &series));
    let words = format!("Removed all: {}", short(&e.title));
    let doc = doc.clone();
    undoable(shell, words, move |()| {
        doc.edit(|d| {
            for x in &kept {
                spine::put_event(d, x);
            }
        });
    });
}

// ── the page ────────────────────────────────────────────────────────────

#[component]
pub fn Calendar() -> Element {
    let doc = use_doc(spine::SPINE);
    let shell = use_shell();
    let mut earlier = use_signal(|| false);
    let now = today();
    let loro = doc.loro();
    let stored = spine::events(&loro);
    let first = first_day(&stored, &now);
    let from = first
        .clone()
        .filter(|_| earlier())
        .unwrap_or_else(|| now.clone());
    let events = agenda(&loro, &from, &now);
    let mut days: Vec<String> = events.iter().map(|e| e.date.clone()).collect();
    days.dedup();
    // How each repeating event repeats, for the words beside its mark.
    let rules: HashMap<String, String> = stored
        .iter()
        .filter_map(|e| {
            let rule = Rule::parse(&e.repeat).ok()?;
            Some((e.id.clone(), every(rule.freq, rule.interval)))
        })
        .collect();
    rsx! {
        section { class: "pane daypage",
            div { class: "panehead",
                h1 { "Calendar" }
                if first.is_some() {
                    button {
                        class: "primary ghost",
                        onclick: move |_| {
                            let shown = earlier();
                            earlier.set(!shown);
                        },
                        if earlier() { "Hide earlier" } else { "Earlier" }
                    }
                }
            }
            EventForm { doc: doc.clone() }
            if events.is_empty() {
                NothingIn {
                    icon: "Book",
                    words: "Nothing planned",
                    answered: doc.synced() || !stored.is_empty(),
                }
            }
            for day in days.iter() {
                {
                    let (name, date) = day_name(day, &now);
                    rsx! {
                        div { key: "{day}", class: "daygroup",
                            h2 {
                                "{name}"
                                if !date.is_empty() {
                                    span { "{date}" }
                                }
                            }
                            div { class: "dayrows",
                                for e in events.iter().filter(|e| &e.date == day) {
                                    EventRow {
                                        key: "{e.id}",
                                        event: e.clone(),
                                        repeats: rules.get(&e.series).cloned().unwrap_or_default(),
                                        on_more: {
                                            let (doc, e) = (doc.clone(), e.clone());
                                            move |(x, y): (f64, f64)| shell.menu(x, y, event_menu(&doc, shell, &e))
                                        },
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// What can be done with an event.
fn event_menu(doc: &Doc, shell: Shell, e: &Meeting) -> Vec<MenuItem> {
    let row = |words: &str, act: fn(&Doc, Shell, &Meeting)| {
        let (doc, e) = (doc.clone(), e.clone());
        MenuItem::call(words, Callback::new(move |()| act(&doc, shell, &e)))
            .icon(TRASH)
            .danger()
    };
    if e.series.is_empty() {
        vec![row("Remove", remove)]
    } else {
        vec![
            row("Remove this one", remove),
            row("Remove all of them", remove_all),
        ]
    }
}

/// A new event: what, when, whether it repeats.
#[component]
fn EventForm(doc: Doc) -> Element {
    let shell = use_shell();
    let mut title = use_signal(String::new);
    let mut date = use_signal(today);
    let mut time = use_signal(first_time);
    let mut repeat = use_signal(|| Repeat::Once);
    let mut add = move || {
        let what = title().trim().to_string();
        if what.is_empty() {
            return;
        }
        // A date field that was emptied: today.
        let day = Some(date()).filter(|d| !d.is_empty()).unwrap_or_else(today);
        add_event(&doc, &what, &day, &time(), repeat());
        let (name, _) = day_name(&day, &today());
        shell.toast(format!("Added: {name}"));
        title.set(String::new());
        date.set(day);
        repeat.set(Repeat::Once);
    };
    let mut add_from_title = add.clone();
    let mut add_from_date = add.clone();
    let mut add_from_time = add.clone();
    rsx! {
        div { class: "evform",
            input {
                class: "evfield evwhat",
                "aria-label": "New event",
                placeholder: "New event",
                "enterkeyhint": "done",
                value: "{title}",
                oninput: move |e| title.set(e.value()),
                onkeydown: move |e: KeyboardEvent| {
                    if entered(&e) {
                        add_from_title();
                    }
                },
            }
            div { class: "evpair",
                input {
                    class: "evfield",
                    r#type: "date",
                    "aria-label": "Date",
                    value: "{date}",
                    oninput: move |e| date.set(e.value()),
                    onkeydown: move |e: KeyboardEvent| {
                        if entered(&e) {
                            add_from_date();
                        }
                    },
                }
                input {
                    class: "evfield",
                    r#type: TIME_FIELD,
                    "aria-label": "Time",
                    value: "{time}",
                    oninput: move |e| time.set(e.value()),
                    onkeydown: move |e: KeyboardEvent| {
                        if entered(&e) {
                            add_from_time();
                        }
                    },
                }
            }
            div { class: "evpair evend",
                button {
                    class: "evfield evrepeat",
                    title: "Repeats",
                    onclick: move |e: MouseEvent| {
                        let (x, y) = menu_at(shell, &e, 5);
                        let rows = Repeat::CHOICES
                            .into_iter()
                            .map(|r| {
                                MenuItem::call(r.words(), Callback::new(move |()| repeat.set(r)))
                                    .checked(repeat() == r)
                            })
                            .collect();
                        shell.menu(x, y, rows);
                    },
                    IconView { icon: REPEAT, size: 15.0 }
                    span { "{repeat().words()}" }
                    IconView { icon: icons::CHEVRON_DOWN, size: 14.0 }
                }
                button { class: "primary", onclick: move |_| add(), "Add" }
            }
        }
    }
}

/// One event on its day.
#[component]
fn EventRow(event: Meeting, repeats: String, on_more: EventHandler<(f64, f64)>) -> Element {
    let shell = use_shell();
    let e = event;
    let link = safe_href(e.link.clone()).map(crate::host::linked);
    let elsewhere = e.app != "drive" && !e.app.is_empty();
    let time = if e.time.eq_ignore_ascii_case("all day") {
        "All day".to_string()
    } else {
        e.time.clone()
    };
    let more = !e.series.is_empty() || !e.place.is_empty() || elsewhere;
    rsx! {
        div { class: "dayrow",
            span { class: "evtime", "{time}" }
            div { class: "daymain",
                div { class: "evtitle", "{e.title}" }
                if more {
                    div { class: "daymeta",
                        if !e.series.is_empty() {
                            span { class: "evagain",
                                IconView { icon: REPEAT, size: 13.0 }
                                if repeats.is_empty() { "Repeats" } else { "{repeats}" }
                            }
                        }
                        if !e.place.is_empty() {
                            span { "{e.place}" }
                        }
                        if let Some(link) = link {
                            a { class: "dayopen", href: "{link}", "Open in {app_label(&e.app)}" }
                        } else if elsewhere {
                            span { "{app_label(&e.app)}" }
                        }
                    }
                }
            }
            button {
                class: "daymore",
                title: "More",
                onclick: move |e: MouseEvent| on_more.call(menu_at(shell, &e, 2)),
                IconView { icon: icons::MORE, size: 18.0 }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_reads_however_it_is_written() {
        assert_eq!(minutes("7:30 PM"), Some(19 * 60 + 30));
        assert_eq!(minutes("19:30"), Some(19 * 60 + 30));
        assert_eq!(minutes("7pm"), Some(19 * 60));
        assert_eq!(minutes("12:15 AM"), Some(15));
        assert_eq!(minutes("12:15 pm"), Some(12 * 60 + 15));
        for words in ["all day", "", "25:00", "13:00 PM", "7", "noon"] {
            assert_eq!(minutes(words), None, "{words}");
        }
        assert_eq!(kept_time("19:00"), "7:00 PM");
        assert_eq!(kept_time("00:05"), "12:05 AM");
        assert_eq!(kept_time("9:00 am"), "9:00 AM");
        assert_eq!(kept_time(" "), "all day");
        assert_eq!(kept_time("after lunch"), "after lunch");
    }

    #[test]
    fn near_days_have_their_names() {
        let name = |date: &str| {
            let (name, date) = day_name(date, "2026-12-29");
            format!("{name}|{date}")
        };
        assert_eq!(name("2026-12-28"), "Yesterday|Monday, Dec 28");
        assert_eq!(name("2026-12-29"), "Today|Tuesday, Dec 29");
        assert_eq!(name("2026-12-30"), "Tomorrow|Wednesday, Dec 30");
        assert_eq!(name("2027-01-02"), "Saturday, Jan 2|");
        assert_eq!(name("2028-01-02"), "Sunday, Jan 2, 2028|");
        assert_eq!(name("soon"), "soon|");
    }

    fn put(doc: &LoroDoc, title: &str, date: &str, time: &str, repeat: Repeat) {
        spine::put_event(
            doc,
            &Meeting {
                id: title.into(),
                title: title.into(),
                date: date.into(),
                time: time.into(),
                repeat: repeat.rule(date),
                ..Meeting::default()
            },
        );
    }

    #[test]
    fn an_event_far_away_still_shows_and_a_day_goes_by_the_clock() {
        let d = LoroDoc::new();
        put(&d, "Dinner", "2026-12-29", "7:00 PM", Repeat::Once);
        put(&d, "Coffee", "2026-12-29", "9:00 AM", Repeat::Once);
        put(&d, "Holiday", "2026-12-29", "all day", Repeat::Once);
        put(&d, "Wedding", "2029-06-02", "2:00 PM", Repeat::Once);
        put(
            &d,
            "Birthday",
            "2020-09-14",
            "all day",
            Repeat::Each(Freq::Yearly),
        );
        put(
            &d,
            "Choir",
            "2026-12-01",
            "6:00 PM",
            Repeat::Each(Freq::Weekly),
        );
        d.commit();
        let all = agenda(&d, "2026-12-29", "2026-12-29");
        let titles: Vec<&str> = all.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles[..4], ["Holiday", "Coffee", "Choir", "Dinner"]);
        let on = |title: &str| -> Vec<&str> {
            all.iter()
                .filter(|e| e.title == title)
                .map(|e| e.date.as_str())
                .collect()
        };
        assert_eq!(on("Birthday"), ["2027-09-14"]);
        assert_eq!(on("Wedding"), ["2029-06-02"]);
        assert_eq!(on("Choir").len(), 13, "twelve weeks of it, and today's");
        assert_eq!(
            first_day(&spine::events(&d), "2026-12-29"),
            None,
            "nothing one-off lies behind"
        );
    }
}
