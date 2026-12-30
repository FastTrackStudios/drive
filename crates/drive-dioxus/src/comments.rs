//! The comments panel every app embeds: a thing's threads (who, when,
//! where in it), replies, resolving, and what each person said of a
//! version (approved, or changes asked for). A file's threads written on a
//! link are here too, and a member says which others links show. Live and
//! offline like any document; the model is [`drive_spine::comments`].
//!
//! ```ignore
//! CommentsPanel { target: Target::File(id), version: hash, now_ms: player_time, on_seek: move |ms| seek(ms) }
//! ```

use dioxus::prelude::*;
use drive_client::loro::{LoroDoc, LoroResult};
use drive_spine::comments::{self, Anchor, Comment, New, Target, Thread, Verdict};

use crate::{Doc, use_doc, use_drive};

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn now() -> i64 {
    crate::env::now_ms() as i64
}

fn clock(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    format!("{}:{:02}", s / 60, s % 60)
}

/// "just now", "5 min ago", "yesterday", or the date.
pub fn ago(ms: i64) -> String {
    let d = (now() - ms).max(0) / 1000;
    match d {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", d / 60),
        3600..86_400 => format!("{} h ago", d / 3600),
        86_400..172_800 => "yesterday".into(),
        _ => {
            let (month, day, year) = crate::env::date_parts(ms as f64);
            format!("{} {}, {}", MONTHS[month as usize % 12], day, year)
        }
    }
}

/// `2 Dec`.
fn day(ms: i64) -> String {
    let (month, day, _) = crate::env::date_parts(ms as f64);
    format!("{day} {}", MONTHS[month as usize % 12])
}

/// Whether it was a link's holder who wrote or said it.
fn is_guest(who: &str) -> bool {
    who.starts_with("guest:")
}

/// How someone is named: a guest is told by a tag, so without the
/// "(guest)" their name is kept with; an address by what is before its `@`.
fn name_of(by: &str) -> &str {
    let name = by.trim();
    let name = name.strip_suffix("(guest)").unwrap_or(name).trim_end();
    match name.split_once('@') {
        Some((who, _)) if !who.is_empty() && !name.contains(' ') => who,
        _ if name.is_empty() => "Someone",
        _ => name,
    }
}

/// `Approved by Dana · 2 Dec`.
fn verdict_words(v: &Verdict) -> String {
    let said = match v.state.as_str() {
        "approved" => "Approved by",
        _ => "Changes asked by",
    };
    format!("{said} {} · {}", name_of(&v.by), day(v.at))
}

/// What a reply's box says before anything is typed: who reads it on their
/// link, when the thread is on one and a guest wrote in it (the last who
/// did).
fn reply_hint(t: &Thread) -> String {
    let on_a_link = !t.root.link.is_empty() || t.root.shown;
    std::iter::once(&t.root)
        .chain(&t.replies)
        .rev()
        .find(|c| on_a_link && is_guest(&c.author) && !c.deleted)
        .map_or("Reply".to_string(), |c| {
            format!("Reply, {} sees it", name_of(&c.by))
        })
}

/// Where a comment points, in words.
fn place(a: &Anchor) -> Option<String> {
    match a {
        Anchor::Whole => None,
        Anchor::Time { start_ms, end_ms } if end_ms > start_ms => {
            Some(format!("{}–{}", clock(*start_ms), clock(*end_ms)))
        }
        Anchor::Time { start_ms, .. } => Some(clock(*start_ms)),
        Anchor::Region { page, .. } => Some(format!("p. {}", page + 1)),
        Anchor::Text { quote, .. } => {
            let q: String = quote.chars().take(40).collect();
            Some(format!(
                "“{q}{}”",
                if quote.chars().count() > 40 {
                    "…"
                } else {
                    ""
                }
            ))
        }
    }
}

const CSS: &str = "
.dcm{display:flex;flex-direction:column;gap:8px;font:14px/1.45 -apple-system,system-ui,sans-serif;color:var(--ink,#f4f4f5)}
.dcm-head{display:flex;align-items:center;gap:8px;flex-wrap:wrap}
.dcm-head b{font-size:12px;letter-spacing:.06em;text-transform:uppercase;color:var(--ink-3,#8b8b94)}
.dcm-rev{margin-left:auto;display:flex;gap:4px}
.dcm-rev button,.dcm-act button,.dcm-compose button{border:0;border-radius:8px;padding:4px 9px;font:inherit;font-size:12.5px;font-weight:650;cursor:pointer;background:var(--surface-2,#1f1f23);color:var(--ink-2,#d4d4d8)}
.dcm-rev button.on-ok{background:rgba(34,197,94,.18);color:#86efac}
.dcm-rev button.on-no{background:rgba(240,194,75,.18);color:#f5d68a}
.dcm-t{background:var(--surface,#141417);border:1px solid #1d1d22;border-radius:12px;padding:9px 11px}
.dcm-t.res{opacity:.6}
.dcm-c{display:flex;flex-direction:column;gap:2px}
.dcm-meta{display:flex;align-items:center;gap:6px;flex-wrap:wrap;font-size:12.5px;color:var(--ink-3,#8b8b94)}
.dcm-meta b{color:var(--ink,#f4f4f5);font-size:13.5px}
.dcm-at{border:0;border-radius:7px;padding:0 7px;background:#2dd4bf;color:#042f2a;font-weight:700;font-size:12px;cursor:pointer}
.dcm-old{font-size:11px;padding:0 6px;border-radius:6px;background:var(--surface-2,#1f1f23)}
.dcm-body{white-space:pre-wrap;overflow-wrap:anywhere}
.dcm-reply{margin:6px 0 0 12px;padding-left:9px;border-left:2px solid var(--rule,#2b2b31)}
.dcm-act{display:flex;gap:4px;margin-top:5px}
.dcm-act button.quiet{background:none;font-weight:500;color:var(--ink-3,#8b8b94)}
.dcm-act button.on{background:rgba(45,212,191,.14);color:var(--accent,#2dd4bf)}
.dcm-reply .dcm-act{margin-top:0}
.dcm-reply .dcm-act button{padding:0;font-size:12px}
.dcm-tag{font-size:11px;line-height:1.5;padding:0 6px;border-radius:6px;border:1px solid var(--rule,#2b2b31);color:var(--ink-3,#8b8b94)}
.dcm-said{display:flex;align-items:center;gap:6px;flex-wrap:wrap;font-size:13px;color:#f5d68a}
.dcm-said.ok{color:#86efac}
.dcm-compose{display:flex;flex-direction:column;gap:6px}
.dcm-compose textarea{min-height:56px;resize:vertical;background:var(--surface,#141417);color:inherit;border:1px solid var(--rule,#2b2b31);border-radius:10px;padding:8px 10px;font:inherit;outline:none}
@media (max-width:599px),(pointer:coarse){.dcm-compose textarea{font-size:16px}.dcm button{min-height:44px}.dcm-row label{min-height:44px}.dcm-row input{width:20px;height:20px}}
.dcm-compose textarea:focus{border-color:var(--accent,#2dd4bf)}
.dcm-row{display:flex;align-items:center;gap:8px}
.dcm-row label{font-size:12.5px;color:var(--ink-3,#8b8b94);display:flex;align-items:center;gap:5px}
.dcm-row button.dcm-send{margin-left:auto;background:var(--ink,#f4f4f5);color:#000}
.dcm-empty{color:var(--ink-3,#8b8b94);font-size:13px}
.dcm-before{display:flex;align-items:center;gap:2px;flex-wrap:wrap;color:var(--ink-3,#8b8b94);font-size:13px}
.dcm-before button{border:0;border-radius:8px;padding:4px 9px;font:inherit;font-weight:650;cursor:pointer;background:none;color:var(--accent,#2dd4bf)}
.dcm-before button.quiet{font-weight:500;color:var(--ink-3,#8b8b94)}
";

/// What every piece of the panel works with: the thing's comments, and who
/// writes here.
#[derive(Clone, PartialEq)]
struct Here {
    doc: Doc,
    /// Their email, or their name where nobody signs in.
    author: String,
    /// How they are shown.
    by: String,
    /// The file version on show; "" for documents.
    version: String,
    /// It is a file: links can show its threads.
    a_file: bool,
}

impl Here {
    /// Change the comments; whether it was done.
    fn edit<R>(&self, f: impl FnOnce(&LoroDoc) -> LoroResult<R>) -> bool {
        let done = self.doc.edit(f);
        if let Err(e) = &done {
            tracing::warn!(doc.id = %self.doc.id, error = %e, "a comment was not kept");
        }
        done.is_ok()
    }

    /// Write a comment, or (`parent`) a reply.
    fn add(&self, body: &str, anchor: Anchor, parent: Option<&str>) -> bool {
        let new = New {
            author: &self.author,
            by: &self.by,
            body,
            anchor,
            version: &self.version,
            parent,
        };
        self.edit(|d| comments::add(d, new, now()))
    }

    /// Say what the one here thinks of the version ("" takes it back).
    fn say(&self, state: &str) {
        self.edit(|d| {
            let (version, who, by) = (&self.version, &self.author, &self.by);
            comments::say(d, version, who, by, "", state, now())
        });
    }

    /// One's own, and any guest's.
    fn may_delete(&self, c: &Comment) -> bool {
        !c.deleted && (c.author == self.author || is_guest(&c.author))
    }
}

fn use_here(target: &Target, version: String, space: &str) -> Here {
    let ctx = use_drive();
    let doc = use_doc(if space.is_empty() {
        target.doc_id()
    } else {
        drive_proto::qualify(space, &target.doc_id())
    });
    let by = ctx.me.peek().name.clone();
    Here {
        doc,
        author: if ctx.who.is_empty() {
            by.clone()
        } else {
            ctx.who
        },
        by,
        version,
        a_file: matches!(target, Target::File(_) | Target::Indexed { .. }),
    }
}

/// The player's time: the app's own (`now_ms`), else its element's.
fn playing_at(now_ms: Option<i64>, player: Option<&str>) -> Option<i64> {
    if now_ms.is_some() {
        return now_ms;
    }
    let id = player?;
    crate::env::eval_f64(&format!(
        "(document.getElementById({id:?})||{{}}).currentTime"
    ))
    .map(|s| (s * 1000.0).round() as i64)
}

/// Jumps the player to a time: the app's own way, else its element's.
fn seeker(on_seek: Option<EventHandler<i64>>, player: Option<String>) -> Option<EventHandler<i64>> {
    if on_seek.is_some() {
        return on_seek;
    }
    let id = player?;
    Some(EventHandler::new(move |ms: i64| {
        crate::env::eval(&format!(
            "(()=>{{const p=document.getElementById({id:?});if(p){{p.currentTime={};p.play()}}}})()",
            ms as f64 / 1000.0
        ));
    }))
}

/// A thing's comments. `version`: the file version on show (its content
/// hash; "" for documents). `now_ms`: the player's time, when there is a
/// player (a new comment can be pinned there). `on_seek`: jump the player
/// to a comment's time.
#[component]
pub fn CommentsPanel(
    target: Target,
    #[props(default)] version: String,
    #[props(default)] now_ms: Option<i64>,
    #[props(default)] on_seek: Option<EventHandler<i64>>,
    /// The DOM id of an `<audio>`/`<video>` element on the page: comments
    /// can be pinned at its current time, and a time plays it from there.
    #[props(default)]
    player: Option<String>,
    /// The org that owns the target (when viewing a shared project from
    /// another org); empty defaults to the active org.
    #[props(default)]
    space: String,
    /// It is out on a link that shows notes now.
    #[props(default)]
    on_a_link: bool,
) -> Element {
    let seek = seeker(on_seek, player.clone());
    let here = use_here(&target, version, &space);
    let mut show_resolved = use_signal(|| false);
    let d = here.doc.loro();
    let mut threads = comments::threads(&d);
    threads.retain(|t| !t.root.deleted || !t.replies.is_empty());
    let unsaid: Vec<String> = comments::unsaid(&threads)
        .filter(|_| on_a_link)
        .map(|t| t.root.id.clone())
        .collect();
    let resolved = threads.iter().filter(|t| t.root.resolved).count();
    let open = threads.len() - resolved;
    threads.retain(|t| show_resolved() || !t.root.resolved);
    let verdicts = comments::verdicts(&d, &here.version);
    // An earlier version was approved, and nobody spoke of this one yet.
    let renewed = !here.version.is_empty()
        && verdicts.is_empty()
        && comments::reviews(&d)
            .iter()
            .any(|r| r.version != here.version && r.state == "approved");
    let mine = verdicts
        .iter()
        .find(|v| v.who == here.author)
        .map(|v| v.state.clone())
        .unwrap_or_default();
    rsx! {
        document::Style { {CSS} }
        div { class: "dcm",
            div { class: "dcm-head",
                b { if open > 0 { "Comments · {open}" } else { "Comments" } }
                if resolved > 0 {
                    button {
                        class: "dcm-old",
                        style: "border:0;cursor:pointer;color:inherit",
                        onclick: move |_| {
                            let v = !show_resolved();
                            show_resolved.set(v);
                        },
                        if show_resolved() { "hide {resolved} resolved" } else { "show {resolved} resolved" }
                    }
                }
                if !here.version.is_empty() {
                    Say { here: here.clone(), mine }
                }
            }
            for v in verdicts {
                div { key: "{v.who}", class: if v.state == "approved" { "dcm-said ok" } else { "dcm-said" },
                    span { "{verdict_words(&v)}" }
                    if is_guest(&v.who) {
                        span { class: "dcm-tag", "guest" }
                    }
                }
            }
            if renewed {
                span { class: "dcm-empty", "New version, not yet approved" }
            }
            if !unsaid.is_empty() {
                Before { here: here.clone(), ids: unsaid }
            }
            if threads.is_empty() {
                span { class: "dcm-empty", "No comments yet." }
            }
            for t in threads {
                ThreadCard { key: "{t.root.id}", here: here.clone(), t: t.clone(), on_seek: seek }
            }
            Composer { here, now_ms, player }
        }
    }
}

/// `3 older notes are not shown on links`.
fn before_words(n: usize) -> String {
    match n {
        1 => "1 older note is not shown on links".into(),
        n => format!("{n} older notes are not shown on links"),
    }
}

/// Said once, of the notes from before links kept to their own: show them,
/// or let them be.
#[component]
fn Before(here: Here, ids: Vec<String>) -> Element {
    let words = before_words(ids.len());
    let decide = move |on: bool| {
        here.edit(|d| ids.iter().try_for_each(|id| comments::show(d, id, on)));
    };
    let hide = decide.clone();
    rsx! {
        div { class: "dcm-before",
            span { "{words}" }
            button { onclick: move |_| decide(true), "Show" }
            button { class: "quiet", onclick: move |_| hide(false), "Leave out" }
        }
    }
}

/// Approve the version on show, or ask for changes; again: take it back.
/// `mine`: what the one here said of it.
#[component]
fn Say(here: Here, mine: String) -> Element {
    let (approved, changes) = (mine == "approved", mine == "changes");
    let (approve, ask) = (here.clone(), here);
    rsx! {
        div { class: "dcm-rev",
            button {
                class: if approved { "on-ok" } else { "" },
                title: "Approve this version",
                onclick: move |_| approve.say(if approved { "" } else { "approved" }),
                "Approve"
            }
            button {
                class: if changes { "on-no" } else { "" },
                title: "Ask for changes to this version",
                onclick: move |_| ask.say(if changes { "" } else { "changes" }),
                "Ask for changes"
            }
        }
    }
}

/// A thread: its first comment, the replies, what can be done with it.
#[component]
fn ThreadCard(here: Here, t: Thread, on_seek: Option<EventHandler<i64>>) -> Element {
    let seek = on_seek;
    let mut replying = use_signal(|| false);
    let resolved = t.root.resolved;
    let of = &t.root.version;
    let older = !here.version.is_empty() && !of.is_empty() && *of != here.version;
    let hint = reply_hint(&t);
    let parent = t.root.id.clone();
    rsx! {
        div { class: if resolved { "dcm-t res" } else { "dcm-t" },
            Comment1 { c: t.root.clone(), older, on_seek: seek }
            for x in t.replies {
                Reply { key: "{x.id}", here: here.clone(), c: x.clone() }
            }
            Acts { here: here.clone(), root: t.root, on_reply: move |()| replying.set(true) }
            if replying() {
                ReplyBox { here, parent, hint, on_done: move |()| replying.set(false) }
            }
        }
    }
}

/// What can be done with a thread. One written on a link is on it already;
/// a member lets links show any other.
#[component]
fn Acts(here: Here, root: Comment, on_reply: EventHandler<()>) -> Element {
    let (resolved, shown) = (root.resolved, root.shown);
    let can_show = here.a_file && root.link.is_empty() && !root.deleted;
    let can_delete = here.may_delete(&root);
    let (on_resolve, on_show, on_delete) = (here.clone(), here.clone(), here);
    let (id_resolve, id_show, id_delete) = (root.id.clone(), root.id.clone(), root.id);
    rsx! {
        div { class: "dcm-act",
            button { onclick: move |_| on_reply.call(()), "Reply" }
            button {
                onclick: move |_| {
                    on_resolve
                        .edit(|d| {
                            comments::resolve(d, &id_resolve, !resolved, &on_resolve.author, now())
                        });
                },
                if resolved { "Reopen" } else { "Resolve" }
            }
            if can_show {
                button {
                    class: if shown { "on" } else { "quiet" },
                    onclick: move |_| {
                        on_show.edit(|d| comments::show(d, &id_show, !shown));
                    },
                    if shown { "On links" } else { "Show on links" }
                }
            }
            if can_delete {
                button {
                    onclick: move |_| {
                        on_delete.edit(|d| comments::delete(d, &id_delete));
                    },
                    "Delete"
                }
            }
        }
    }
}

/// A reply in a thread.
#[component]
fn Reply(here: Here, c: Comment) -> Element {
    let can_delete = here.may_delete(&c);
    let id = c.id.clone();
    rsx! {
        div { class: "dcm-reply",
            Comment1 { c, older: false, on_seek: None }
            if can_delete {
                div { class: "dcm-act",
                    button {
                        class: "quiet",
                        onclick: move |_| {
                            here.edit(|d| comments::delete(d, &id));
                        },
                        "Delete"
                    }
                }
            }
        }
    }
}

/// Where a reply is written; `hint`: what it says while it is empty.
#[component]
fn ReplyBox(here: Here, parent: String, hint: String, on_done: EventHandler<()>) -> Element {
    let mut draft = use_signal(String::new);
    rsx! {
        div { class: "dcm-compose", style: "margin-top:6px",
            textarea {
                placeholder: "{hint}",
                value: "{draft}",
                oninput: move |e| draft.set(e.value()),
            }
            div { class: "dcm-row",
                button { onclick: move |_| on_done.call(()), "Cancel" }
                button {
                    class: "dcm-send",
                    onclick: move |_| {
                        let text = draft().trim().to_string();
                        if text.is_empty() || here.add(&text, Anchor::Whole, Some(&parent)) {
                            on_done.call(());
                        }
                    },
                    "Reply"
                }
            }
        }
    }
}

/// Where a new comment is written, at the player's time when there is a
/// player.
#[component]
fn Composer(here: Here, now_ms: Option<i64>, player: Option<String>) -> Element {
    let has_clock = now_ms.is_some() || player.is_some();
    let mut draft = use_signal(String::new);
    let mut pin = use_signal(|| true);
    let send = move |_| {
        let text = draft().trim().to_string();
        if text.is_empty() {
            return;
        }
        let at = pin()
            .then(|| playing_at(now_ms, player.as_deref()))
            .flatten();
        let anchor = at.map_or(Anchor::Whole, |ms| Anchor::Time {
            start_ms: ms,
            end_ms: ms,
        });
        if here.add(&text, anchor, None) {
            draft.set(String::new());
        }
    };
    rsx! {
        div { class: "dcm-compose",
            textarea {
                placeholder: "Add a comment",
                value: "{draft}",
                oninput: move |e| draft.set(e.value()),
            }
            div { class: "dcm-row",
                if has_clock {
                    label {
                        input {
                            r#type: "checkbox",
                            checked: pin(),
                            onchange: move |e: FormEvent| pin.set(e.checked()),
                        }
                        match now_ms {
                            Some(ms) => rsx! { "at {clock(ms)}" },
                            None => rsx! { "at the current time" },
                        }
                    }
                }
                button { class: "dcm-send", onclick: send, "Comment" }
            }
        }
    }
}

/// A comment as it reads: where, who, when, and its words.
#[component]
fn Comment1(c: Comment, older: bool, on_seek: Option<EventHandler<i64>>) -> Element {
    let at = match c.anchor {
        Anchor::Time { start_ms, .. } => Some(start_ms),
        _ => None,
    };
    let where_ = place(&c.anchor);
    // A thread is on a link as a whole: its first comment says so.
    let on_a_link = c.parent.is_empty() && !c.link.is_empty();
    rsx! {
        div { class: "dcm-c",
            div { class: "dcm-meta",
                if let (Some(ms), Some(label), Some(seek)) = (at, where_.clone(), on_seek) {
                    button {
                        class: "dcm-at",
                        title: "Play from here",
                        onclick: move |_| seek.call(ms),
                        "{label}"
                    }
                } else if let Some(label) = where_ {
                    span { class: "dcm-old", "{label}" }
                }
                b { "{name_of(&c.by)}" }
                if is_guest(&c.author) {
                    span { class: "dcm-tag", "guest" }
                }
                if on_a_link {
                    span { class: "dcm-tag", "link" }
                }
                span { "{ago(c.created)}" }
                if c.edited > 0 {
                    span { "· edited" }
                }
                if older {
                    span { class: "dcm-old", "earlier version" }
                }
                if c.resolved {
                    span { class: "dcm-old", "resolved by {name_of(&c.resolved_by)}" }
                }
            }
            if c.deleted {
                div { class: "dcm-body", style: "font-style:italic;opacity:.6", "Deleted" }
            } else {
                div { class: "dcm-body", "{c.body}" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(author: &str, by: &str) -> Comment {
        Comment {
            id: "1".into(),
            parent: String::new(),
            author: author.into(),
            by: by.into(),
            created: 1,
            edited: 0,
            body: "Louder".into(),
            resolved: false,
            resolved_by: String::new(),
            resolved_at: 0,
            deleted: false,
            version: String::new(),
            link: String::new(),
            shown: false,
            unsaid: false,
            anchor: Anchor::Whole,
        }
    }

    #[test]
    fn people_go_by_their_names() {
        for (by, name) in [
            ("Dana", "Dana"),
            ("Dana (guest)", "Dana"),
            ("sam@example.com", "sam"),
            ("DJ @ night", "DJ @ night"),
            (" (guest)", "Someone"),
            ("", "Someone"),
        ] {
            assert_eq!(name_of(by), name, "{by:?}");
        }
    }

    #[test]
    fn a_range_shows_both_its_ends_and_a_moment_one() {
        let at = |start_ms, end_ms| place(&Anchor::Time { start_ms, end_ms });
        assert_eq!(at(45_000, 54_000).as_deref(), Some("0:45–0:54"));
        assert_eq!(at(125_400, 125_400).as_deref(), Some("2:05"));
    }

    #[test]
    fn a_verdict_says_who_and_when() {
        let mut v = Verdict {
            who: "guest:k1".into(),
            state: "approved".into(),
            by: "Dana (guest)".into(),
            at: 1_796_212_800_000,
            link: "l1".into(),
        };
        assert_eq!(verdict_words(&v), "Approved by Dana · 2 Dec");
        v.state = "changes".into();
        assert_eq!(verdict_words(&v), "Changes asked by Dana · 2 Dec");
    }

    #[test]
    fn a_reply_says_which_guest_reads_it() {
        let mut t = Thread {
            root: note("sam@example.com", "Sam"),
            replies: vec![note("guest:Dana#k1", "Dana")],
        };
        assert_eq!(reply_hint(&t), "Reply");
        t.root.shown = true;
        assert_eq!(reply_hint(&t), "Reply, Dana sees it");
        t.replies[0].deleted = true;
        assert_eq!(reply_hint(&t), "Reply");
        t.root = note("guest:Kim#k2", "Kim (guest)");
        t.root.link = "l1".into();
        assert_eq!(reply_hint(&t), "Reply, Kim sees it");
    }
}
