//! The history panel every app embeds: who changed a document, when and
//! what, by person and sitting; pick one to see what was written and taken
//! out, and make the document read as it did then. The model is
//! [`drive_spine::history`].
//!
//! ```ignore
//! HistoryPanel { doc }
//! ```
//!
//! It reads from the newest change back, a slice at a time with the page
//! drawing in between, and only as far as it shows; what a sitting changed
//! is worked out when somebody opens it.

use std::cell::Cell;
use std::rc::Rc;

use dioxus::prelude::*;
use drive_client::loro::{Frontiers, ID, LoroResult};
use drive_spine::history::{self, Did, History, Line, Look, Mark, Piece};

pub use drive_client::sleep;

use crate::{Doc, OrgMember, Status, env, use_drive, use_members};

/// Sittings shown at first, and each time more are asked for.
const PAGE: usize = 12;

/// Changes read before the page gets a turn: a few milliseconds' worth.
const SLICE: usize = 1000;

/// While somebody writes, the list is read again once they pause this long.
const SETTLE_MS: u32 = 1200;

const DAY_MS: f64 = 86_400_000.0;

/// A document that was just made to read as it did earlier.
#[derive(Clone)]
pub struct Restored {
    /// "Back to yesterday 14:10".
    pub words: String,
    /// Takes it back, once; what was written since then stays. It works
    /// after the panel is gone, too.
    pub undo: Rc<dyn Fn()>,
}

/// Make a document read as it did at `version`, sent and kept like any
/// edit. Gives what takes it back; `None` when it reads like that already.
///
/// # Errors
///
/// A version the document does not have.
pub fn put_back(doc: &Doc, version: &Frontiers, author: &str) -> LoroResult<Option<Rc<dyn Fn()>>> {
    let before = doc.peek().state_frontiers();
    doc.edit(|d| history::restore(d, version))?;
    let after = doc.peek().state_frontiers();
    if after == before {
        return Ok(None);
    }
    let (doc, author, done) = (doc.clone(), author.to_string(), Cell::new(false));
    Ok(Some(Rc::new(move || {
        if done.replace(true) {
            return;
        }
        match history::undo_restore(&doc.peek(), &before, &after, &author) {
            Ok(edit) => doc.import(&edit),
            Err(why) => tracing::warn!(%why, "a restore could not be undone"),
        }
    })))
}

/// "today 14:10", "yesterday 14:10", "Dec 3 14:10": when something happened
/// (ms since the epoch; 0: nobody wrote it down). Where the time zone is not
/// known, how long ago it was.
pub fn when(ms: i64) -> String {
    if ms <= 0 {
        return "earlier".into();
    }
    let ms = ms as f64;
    let Some((hour, minute)) = env::clock(ms) else {
        return crate::comments::ago(ms as i64);
    };
    let now = env::now_ms();
    let day = day(
        env::date_parts(ms),
        env::date_parts(now),
        env::date_parts(now - DAY_MS),
    );
    format!("{day} {hour}:{minute:02}")
}

/// (month 0–11, day, year), as [`env::date_parts`] gives it.
type Date = (u32, u32, i64);

fn day(on: Date, today: Date, yesterday: Date) -> String {
    const M: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    if on == today {
        return "today".into();
    }
    if on == yesterday {
        return "yesterday".into();
    }
    let (month, day, year) = on;
    let day = format!("{} {day}", M[month as usize % 12]);
    if year == today.2 {
        day
    } else {
        format!("{day}, {year}")
    }
}

/// The author on a change as a person says it: "You", a member by name, a
/// computer or an address as it is.
pub fn person(who: &str, me: &str, members: &[OrgMember]) -> String {
    if who.is_empty() {
        return "Someone".into();
    }
    if who == me {
        return "You".into();
    }
    if who.starts_with("drive rules") {
        return "Rules".into();
    }
    members
        .iter()
        .find(|m| !m.name.is_empty() && m.email.eq_ignore_ascii_case(who))
        .map_or_else(
            || who.trim_start_matches("agent: ").to_string(),
            |m| m.name.clone(),
        )
}

const CSS: &str = "
.dhs{display:flex;flex-direction:column;font:14px/1.45 -apple-system,system-ui,sans-serif;color:var(--ink,#f4f4f5)}
.dhs button{border:0;background:none;color:inherit;font:inherit;text-align:left;cursor:pointer}
.dhs-s{border-top:1px solid var(--rule,#2b2b31)}
.dhs-s:first-of-type{border-top:0}
.dhs-row{display:flex;align-items:baseline;gap:4px 10px;flex-wrap:wrap;width:100%;padding:9px 6px;border-radius:8px}
.dhs-row:hover,.dhs-s.on .dhs-row{background:var(--surface-2,#1f1f23)}
.dhs-row b{font-weight:650;overflow-wrap:anywhere}
.dhs-when{color:var(--ink-2,#a1a1aa)}
.dhs-n{margin-left:auto;color:var(--ink-3,#8b8b94);font-size:13px;white-space:nowrap}
.dhs-open{display:flex;flex-direction:column;align-items:flex-start;gap:8px;padding:8px 6px 14px}
.dhs-line{max-width:100%;overflow-wrap:anywhere;color:var(--ink-2,#a1a1aa)}
.dhs-of{color:var(--ink-3,#8b8b94)}
.dhs-text{align-self:stretch;max-height:320px;overflow:auto;white-space:pre-wrap;overflow-wrap:anywhere;color:var(--ink-2,#a1a1aa)}
.dhs ins,.dhs del{border-radius:3px;padding:0 1px}
.dhs ins{text-decoration:none;color:#86efac;background:rgba(34,197,94,.14)}
.dhs del{color:#fca5a5;background:rgba(239,68,68,.12)}
.dhs-quiet{color:var(--ink-3,#8b8b94);font-size:13px;padding:6px}
.dhs .dhs-do{align-self:flex-start;height:34px;padding:0 13px;border-radius:9px;background:var(--surface-2,#1f1f23);color:var(--ink,#f4f4f5);font-size:13.5px;font-weight:650}
.dhs-told{display:flex;align-items:center;justify-content:space-between;gap:10px;padding:4px 6px}
.dhs-wait{display:flex;flex-direction:column;gap:8px;padding:8px 6px}
.dhs-wait i{height:14px;border-radius:7px;background:var(--surface-2,#1f1f23)}
.dhs-wait i:nth-child(2){width:80%;opacity:.7}
.dhs-wait i:nth-child(3){width:55%;opacity:.45}
@media (max-width:599px),(pointer:coarse){.dhs-row,.dhs .dhs-do{min-height:44px}.dhs-row{align-items:center}}
";

/// A document's history: by person and sitting, newest first.
#[component]
pub fn HistoryPanel(
    doc: Doc,
    /// The app's own message for a restore, with its Undo; without one the
    /// panel says it.
    #[props(default)]
    on_restored: Option<EventHandler<Restored>>,
) -> Element {
    rsx! {
        document::Style { {CSS} }
        // Another document starts over.
        for doc in [doc.clone()] {
            Sittings { key: "{doc.id}", doc: doc.clone(), on_restored }
        }
    }
}

/// The history read far enough to show `want` sittings, and again when the
/// document changes.
fn use_read(doc: &Doc, want: Signal<usize>) -> Resource<History> {
    let doc = doc.clone();
    // The document's state the list on show was read at.
    let shown = use_hook(|| Rc::new(Cell::new(None::<u64>)));
    use_resource(move || {
        let (rev, want) = (doc.rev(), want());
        let writing = shown.get().is_some_and(|at| at != rev);
        let (doc, shown) = (doc.peek(), shown.clone());
        async move {
            if writing {
                sleep(SETTLE_MS).await;
            }
            let mut history = History::of(&doc);
            loop {
                history.read(&doc, SLICE);
                if history.complete(want) {
                    break;
                }
                sleep(0).await;
            }
            if !history.sittings().is_empty() {
                shown.set(Some(rev));
            }
            history
        }
    })
}

/// Which of the sittings read begins with a change.
fn position(history: &History, first: ID) -> Option<usize> {
    history.sittings().iter().position(|s| s.first == first)
}

/// One sitting in the list.
struct Row {
    first: ID,
    who: String,
    when: String,
    span: String,
    changes: String,
    latest: bool,
}

#[component]
fn Sittings(doc: Doc, on_restored: Option<EventHandler<Restored>>) -> Element {
    let ctx = use_drive();
    let org = doc.id.split_once('/').map_or("", |(org, _)| org);
    let members = use_members(org);
    let me = if ctx.who.is_empty() {
        ctx.me.peek().name.clone()
    } else {
        ctx.who.clone()
    };
    let mut want = use_signal(|| PAGE);
    let mut picked = use_signal(|| None::<ID>);
    let mut told = use_signal(|| None::<(String, Option<Rc<dyn Fn()>>)>);
    let read = use_read(&doc, want);
    let looked = {
        let doc = doc.clone();
        use_resource(move || {
            let (first, doc) = (picked(), doc.peek());
            // The latest goes on while somebody writes; one before it is done.
            let goes_on = first.is_some_and(|first| {
                let read = read.peek();
                read.as_ref()
                    .is_some_and(|h| position(h, first).is_some_and(|i| h.is_latest(i)))
            });
            if goes_on {
                let _ = read.read();
            }
            async move {
                let first = first?;
                // The row opens first.
                sleep(0).await;
                let read = read.peek();
                let history = read.as_ref()?;
                let look = history.look(&doc, position(history, first)?);
                Some((first, look))
            }
        })
    };
    let restore = {
        let (doc, me) = (doc.clone(), me.clone());
        use_callback(move |first: ID| {
            let version = read.peek().as_ref().and_then(|history| {
                let i = position(history, first)?;
                let words = match history.sittings()[i].to * 1000 {
                    0 => "Restored".to_string(),
                    at => format!("Back to {}", when(at)),
                };
                Some((history.version(&doc.peek(), i)?, words))
            });
            let done = version.map(|(version, words)| (put_back(&doc, &version, &me), words));
            match done {
                Some((Ok(Some(undo)), words)) => {
                    picked.set(None);
                    match on_restored {
                        Some(tell) => tell.call(Restored { words, undo }),
                        None => told.set(Some((words, Some(undo)))),
                    }
                }
                Some((Ok(None), _)) => told.set(Some(("It reads like that already".into(), None))),
                Some((Err(_), _)) | None => {
                    told.set(Some(("This version could not be restored".into(), None)));
                }
            }
        })
    };

    let read = read.read();
    let Some(history) = read.as_ref() else {
        return rsx! {
            div { class: "dhs", Reading {} }
        };
    };
    if history.sittings().is_empty() {
        // Nothing here yet is not nothing: the node, or this device's copy
        // when there is no node to ask, has to have answered.
        let sure = doc.synced() || (doc.restored() && (ctx.status)() == Status::Offline);
        return rsx! {
            div { class: "dhs",
                if sure {
                    span { class: "dhs-quiet", "No history yet" }
                } else {
                    Reading {}
                }
            }
        };
    }
    let restorable = history::restorable(&doc.id);
    let known = members.read();
    let known: &[OrgMember] = match known.as_ref() {
        Some(Ok(members)) => members,
        _ => &[],
    };
    let rows: Vec<Row> = history
        .sittings()
        .iter()
        .take(want())
        .enumerate()
        .map(|(i, s)| {
            let (from, to) = (when(s.from * 1000), when(s.to * 1000));
            Row {
                first: s.first,
                who: person(&s.who, &me, known),
                span: if from == to {
                    to.clone()
                } else {
                    format!("{from} to {to}")
                },
                when: to,
                changes: match s.changes {
                    1 => "1 change".into(),
                    n => format!("{n} changes"),
                },
                latest: history.is_latest(i),
            }
        })
        .collect();
    let earlier = history.sittings().len() > rows.len();
    let reading = rows.len() < want() && !history.finished();
    let looked = looked.read().clone().flatten();
    rsx! {
        div { class: "dhs",
            if let Some((words, undo)) = told() {
                div { class: "dhs-told", role: "status",
                    span { "{words}" }
                    if let Some(undo) = undo {
                        button {
                            class: "dhs-do",
                            onclick: move |_| {
                                undo();
                                told.set(None);
                            },
                            "Undo"
                        }
                    }
                }
            }
            for r in rows {
                {
                    let (first, latest, open) = (r.first, r.latest, picked() == Some(r.first));
                    let look = looked.as_ref().filter(|(of, _)| *of == first).map(|(_, l)| l.clone());
                    rsx! {
                        div { key: "{first}", class: if open { "dhs-s on" } else { "dhs-s" },
                            button {
                                class: "dhs-row",
                                title: "{r.span}",
                                "aria-expanded": if open { "true" } else { "false" },
                                onclick: move |_| {
                                    told.set(None);
                                    picked.set((!open).then_some(first));
                                },
                                b { "{r.who}" }
                                span { class: "dhs-when", "{r.when}" }
                                span { class: "dhs-n", "{r.changes}" }
                            }
                            if open {
                                div { class: "dhs-open",
                                    match look {
                                        None => rsx! {
                                            Reading {}
                                        },
                                        Some(None) => rsx! {
                                            span { class: "dhs-line", "These changes could not be read" }
                                        },
                                        Some(Some(look)) => rsx! {
                                            Changes { look }
                                        },
                                    }
                                    // The latest is how it reads now.
                                    if restorable && !latest {
                                        button { class: "dhs-do", onclick: move |_| restore.call(first), "Restore this version" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if reading {
                Reading {}
            } else if earlier {
                button {
                    class: "dhs-row",
                    onclick: move |_| {
                        let more = want() + PAGE;
                        want.set(more);
                    },
                    span { class: "dhs-when", "Show earlier" }
                }
            }
        }
    }
}

/// On its way.
#[component]
fn Reading() -> Element {
    rsx! {
        div { class: "dhs-wait", role: "status", "aria-label": "Loading",
            for i in 0..3 {
                i { key: "{i}" }
            }
        }
    }
}

/// What a sitting changed.
#[component]
fn Changes(look: Look) -> Element {
    rsx! {
        if look.lines.is_empty() {
            span { class: "dhs-line", "No visible changes" }
        }
        for (i , line) in look.lines.iter().enumerate() {
            Changed { key: "{i}", line: line.clone() }
        }
        if look.more > 0 {
            span { class: "dhs-line", "and {look.more} more" }
        }
        if !look.whole {
            span { class: "dhs-line", "and more before that" }
        }
    }
}

#[component]
fn Changed(line: Line) -> Element {
    match line {
        Line::Text { of, pieces } => rsx! {
            div { class: "dhs-text",
                if !of.is_empty() {
                    div { class: "dhs-of", "{capital(&of)}" }
                }
                for (i , Piece { mark , text }) in pieces.into_iter().enumerate() {
                    match mark {
                        Mark::Kept => rsx! {
                            span { key: "{i}", "{text}" }
                        },
                        Mark::Added => rsx! {
                            ins { key: "{i}", "{text}" }
                        },
                        Mark::Removed => rsx! {
                            del { key: "{i}", "{text}" }
                        },
                    }
                }
            }
        },
        Line::Value { of, was, is } => {
            let to = !was.is_empty() && !is.is_empty();
            rsx! {
                span { class: "dhs-line",
                    span { class: "dhs-of", "{capital(&of)}: " }
                    if !was.is_empty() {
                        del { "{was}" }
                    }
                    if to {
                        " to "
                    }
                    if !is.is_empty() {
                        ins { "{is}" }
                    }
                }
            }
        }
        Line::Thing { did, name } => rsx! {
            span { class: "dhs-line",
                span { class: "dhs-of", "{said(did)} " }
                "{name}"
            }
        },
        Line::Count { did, n, of } => {
            let of = if of.is_empty() {
                String::new()
            } else {
                format!(" in {of}")
            };
            rsx! {
                span { class: "dhs-line",
                    span { class: "dhs-of", "{said(did)} " }
                    "{n}{of}"
                }
            }
        }
    }
}

fn said(did: Did) -> &'static str {
    match did {
        Did::Added => "Added",
        Did::Changed => "Changed",
        Did::Moved => "Moved",
        Did::Removed => "Removed",
    }
}

/// With its first letter large.
fn capital(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_read_as_people_say_them() {
        let (today, yesterday) = ((0, 1, 2027), (11, 31, 2026));
        assert_eq!(day(today, today, yesterday), "today");
        assert_eq!(day(yesterday, today, yesterday), "yesterday");
        assert_eq!(day((11, 3, 2026), today, yesterday), "Dec 3, 2026");
        assert_eq!(day((2, 9, 2027), (5, 2, 2027), yesterday), "Mar 9");
        assert_eq!(when(0), "earlier");
    }

    #[test]
    fn authors_have_names() {
        let mia = OrgMember {
            email: "mia@example.com".into(),
            name: "Mia".into(),
            ..OrgMember::default()
        };
        let members = [mia];
        let name = |who: &str| person(who, "sam@example.com", &members);
        assert_eq!(name("Mia@example.com"), "Mia");
        assert_eq!(name("sam@example.com"), "You");
        assert_eq!(name("lee@example.com"), "lee@example.com");
        assert_eq!(name("Voyager"), "Voyager");
        assert_eq!(name("agent: helper on Voyager"), "helper on Voyager");
        assert_eq!(name("drive rules (node)"), "Rules");
        assert_eq!(name(""), "Someone");
        assert_eq!(capital("élan · done"), "Élan · done");
    }
}
