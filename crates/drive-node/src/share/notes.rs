//! What a link's holder says of its files: notes, at a moment or a page,
//! replies, and a verdict on a version (approved, or changes asked for).
//! And what the org reads of it: a project's files with notes, and a line
//! in its Inbox.
//!
//! A file's notes are its comments (`drive_spine::comments`), in the org the
//! file belongs to: the panel beside the file in the app shows the same
//! ones. A link shows the threads written on it, and those a member lets
//! links show ([`shows`]); nothing else of the org's.
//!
//! The link is the permission, the name is the holder's own. What someone
//! may change is what their browser wrote ([`Guest::key`]), for
//! [`EDIT_MS`]. How much they may write is bounded ([`Limits`]).

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use drive_files::links::{self, What};
use drive_files::projects::{self, Part, Project};
use drive_files::{now_ms, tree};
use drive_spine::comments::{self, Anchor, Comment, New, Target, Thread, Verdict};
use futures::StreamExt;
use loro::LoroDoc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::gate::quiet;
use super::visits::{self, Guest};
use super::{Resolved, enter};
use crate::catalog::{Catalog, fail, q};
use crate::store::Found;

/// How long someone may change what they wrote.
const EDIT_MS: i64 = 15 * 60 * 1000;
/// The longest name and note, in characters.
const NAME_MAX: usize = 80;
const BODY_MAX: usize = 4000;
/// How many threads a file has before no guest starts another.
const THREADS_MAX: usize = 1000;
/// A page past this is no page of a document.
const PAGES_MAX: i64 = 1_000_000;

// ── the rules ───────────────────────────────────────────────────────────

/// Which threads a link shows (`link`: its id, [`links::id_of`]): those
/// written on it, and those a member lets links show. Replies come with
/// their thread.
pub(crate) fn shows(link: &str, t: &Thread) -> bool {
    let written_here = !link.is_empty() && t.root.link == link;
    !t.root.deleted && (written_here || t.root.shown)
}

/// The threads of a file a link shows, oldest first.
fn shown(d: &LoroDoc, link: &str) -> Vec<Thread> {
    let mut all = comments::threads(d);
    all.retain(|t| shows(link, t));
    all
}

/// Why something was not done: the status, and what to tell whoever asked.
#[derive(Clone, Copy, Debug, PartialEq)]
struct No(StatusCode, &'static str);

const MISSING: No = No(StatusCode::NOT_FOUND, "This is not on the link.");
const NOTES_OFF: No = No(StatusCode::FORBIDDEN, "Notes are off on this link.");
const APPROVING_OFF: No = No(StatusCode::FORBIDDEN, "Approving is off on this link.");
const NAME_AND_NOTE: No = No(
    StatusCode::BAD_REQUEST,
    "A name and a note, please (up to 80 and 4000 characters).",
);
const YES_OR_CHANGES: No = No(
    StatusCode::BAD_REQUEST,
    "Approve this version, or ask for changes.",
);
const SAY_WHAT: No = No(
    StatusCode::BAD_REQUEST,
    "Say what to change first: leave a note.",
);
const NOT_YOURS: No = No(
    StatusCode::FORBIDDEN,
    "Only whoever wrote a note can change it.",
);
const TOO_LATE: No = No(
    StatusCode::FORBIDDEN,
    "A note can be changed for 15 minutes.",
);
const TOO_MANY: No = No(
    StatusCode::TOO_MANY_REQUESTS,
    "Too many notes, try again in a minute",
);
const UNSAVED: No = No(
    StatusCode::INTERNAL_SERVER_ERROR,
    "That was not saved. Try again.",
);

impl IntoResponse for No {
    fn into_response(self) -> Response {
        quiet((self.0, Json(json!({ "error": self.1 }))).into_response())
    }
}

fn unsaved(e: impl std::fmt::Display) -> No {
    tracing::warn!(error = %e, "what a guest wrote did not save");
    UNSAVED
}

/// A guest's name as they typed it, without the "(guest)" it is kept with.
pub(crate) fn guest_name(raw: &str) -> &str {
    let mut name = raw.trim();
    loop {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with("(guest)") {
            name = name[..name.len() - "(guest)".len()].trim_end();
        } else {
            break;
        }
    }
    name
}

/// The name on a note, when it is one.
fn signed(raw: &str) -> Result<&str, No> {
    let name = guest_name(raw);
    let fits = !name.is_empty() && name.chars().count() <= NAME_MAX;
    if fits && !name.chars().any(char::is_control) {
        Ok(name)
    } else {
        Err(NAME_AND_NOTE)
    }
}

/// The words of a note, when there are some.
fn worded(raw: &str) -> Result<&str, No> {
    let body = raw.trim();
    if body.is_empty() || body.chars().count() > BODY_MAX {
        Err(NAME_AND_NOTE)
    } else {
        Ok(body)
    }
}

/// How a guest's name is kept.
fn kept_name(name: &str) -> String {
    if name.is_empty() {
        "Guest".into()
    } else {
        format!("{name} (guest)")
    }
}

/// How someone is named to a link's holder: never "(guest)", never an
/// address (`Sam <sam@example.com>` is `Sam`, `sam@example.com` is `sam`).
fn person(by: &str) -> &str {
    let name = guest_name(by);
    let name = match name.split_once('@') {
        Some((before, _)) => before.split('<').next().unwrap_or("").trim(),
        None => name,
    };
    if name.is_empty() { "Someone" } else { name }
}

fn is_guest(c: &Comment) -> bool {
    c.author.starts_with("guest:")
}

/// Whether the browser marked `me` wrote a comment.
fn wrote(c: &Comment, me: &str) -> bool {
    c.author
        .strip_prefix("guest:")
        .and_then(|a| a.rsplit_once('#'))
        .is_some_and(|(_, key)| key == me)
}

/// Where a note points: from one moment to a later one, at a moment, at a
/// page, or at the whole file.
fn anchor(at_ms: Option<i64>, until_ms: Option<i64>, page: Option<i64>) -> Anchor {
    match (at_ms, page) {
        (Some(at), _) if at >= 0 => Anchor::Time {
            start_ms: at,
            end_ms: until_ms.filter(|u| *u > at).unwrap_or(at),
        },
        (_, Some(page)) if (0..PAGES_MAX).contains(&page) => Anchor::Region {
            page,
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
        },
        _ => Anchor::Whole,
    }
}

/// The thread a new note belongs to: none for one of its own (while the
/// file has room), else the root of the one it answers, however deep.
fn thread_for(d: &LoroDoc, link: &str, parent: Option<&str>) -> Result<Option<String>, No> {
    let Some(parent) = parent.filter(|p| !p.is_empty()) else {
        return if comments::threads(d).len() < THREADS_MAX {
            Ok(None)
        } else {
            Err(TOO_MANY)
        };
    };
    shown(d, link)
        .into_iter()
        .find(|t| t.root.id == parent || t.replies.iter().any(|x| x.id == parent && !x.deleted))
        .ok_or(MISSING)
        .and_then(|t| {
            if t.replies.len() < 100 {
                Ok(Some(t.root.id))
            } else {
                Err(TOO_MANY)
            }
        })
}

/// A comment the link shows, that `me` wrote and may still change.
fn own(d: &LoroDoc, link: &str, id: &str, me: &str, now: i64) -> Result<(), No> {
    let c = shown(d, link)
        .into_iter()
        .flat_map(|t| std::iter::once(t.root).chain(t.replies))
        .find(|c| c.id == id && !c.deleted)
        .ok_or(MISSING)?;
    if !wrote(&c, me) {
        Err(NOT_YOURS)
    } else if now - c.created > EDIT_MS {
        Err(TOO_LATE)
    } else {
        Ok(())
    }
}

/// Whether the link has a note that is not done yet: what asking for
/// changes needs.
fn asks_something(d: &LoroDoc, link: &str) -> bool {
    shown(d, link)
        .iter()
        .filter(|t| !t.root.resolved)
        .flat_map(|t| std::iter::once(&t.root).chain(&t.replies))
        .any(|c| c.link == link && !c.deleted)
}

// ── how much ────────────────────────────────────────────────────────────

const MINUTE_MS: i64 = 60 * 1000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;
/// What one browser may write on one link in a minute and in a day, and
/// everyone together on it in a minute.
const EACH_A_MINUTE: u32 = 10;
const EACH_A_DAY: u32 = 300;
const ALL_A_MINUTE: u32 = 60;
/// How many counts are held at once.
const COUNTS_MAX: usize = 10_000;

/// Writes in the minute and the day begun by the first of them.
#[derive(Clone, Copy, Default)]
struct Count {
    minute: i64,
    in_minute: u32,
    day: i64,
    in_day: u32,
}

impl Count {
    /// The count at `now`: what is over starts again.
    fn at(self, now: i64) -> Count {
        let mut c = self;
        if now - c.minute >= MINUTE_MS {
            (c.minute, c.in_minute) = (now, 0);
        }
        if now - c.day >= DAY_MS {
            (c.day, c.in_day) = (now, 0);
        }
        c
    }

    fn one_more(self) -> Count {
        Count {
            in_minute: self.in_minute + 1,
            in_day: self.in_day + 1,
            ..self
        }
    }
}

/// How much was written on each link lately, and by which browser. In
/// memory: a restart starts the counts again.
#[derive(Default)]
struct Limits {
    counts: Mutex<HashMap<String, Count>>,
}

impl Limits {
    /// Count one more write by `browser` on `link`; false when it is one
    /// too many (and is not counted).
    fn take(&self, link: &str, browser: &str, now: i64) -> bool {
        let mut counts = self.counts.lock().expect("the counts");
        if counts.len() >= COUNTS_MAX {
            counts.retain(|_, c| now - c.day < DAY_MS);
        }
        if counts.len() >= COUNTS_MAX {
            counts.retain(|_, c| now - c.minute < MINUTE_MS);
        }
        if counts.len() >= COUNTS_MAX {
            return false;
        }
        let whose = format!("{link} {browser}");
        let read = |k: &str| counts.get(k).copied().unwrap_or_default().at(now);
        let (theirs, all) = (read(&whose), read(link));
        if theirs.in_minute >= EACH_A_MINUTE
            || theirs.in_day >= EACH_A_DAY
            || all.in_minute >= ALL_A_MINUTE
        {
            return false;
        }
        counts.insert(whose, theirs.one_more());
        counts.insert(link.to_string(), all.one_more());
        true
    }
}

static LIMITS: LazyLock<Limits> = LazyLock::new(Limits::default);

/// How long several of a kind on one file are one line in the Inbox.
const ONE_LINE_MS: i64 = 10 * MINUTE_MS;

/// What the Inbox was told lately.
#[derive(Default)]
struct Told {
    last: Mutex<HashMap<String, i64>>,
}

impl Told {
    /// Whether this is the first of its kind in [`ONE_LINE_MS`].
    fn first(&self, what: String, now: i64) -> bool {
        let mut last = self.last.lock().expect("what was told");
        last.retain(|_, at| now - *at < ONE_LINE_MS);
        if last.contains_key(&what) || last.len() >= COUNTS_MAX {
            return false;
        }
        last.insert(what, now);
        true
    }
}

static TOLD: LazyLock<Told> = LazyLock::new(Told::default);

// ── what is answered ────────────────────────────────────────────────────

/// Where a version stands, as its link's holder reads it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub(crate) struct Standing {
    pub guest: bool,
    /// `approved` or `changes`.
    pub state: String,
    pub by: String,
    pub at: i64,
}

fn standing(verdicts: &[Verdict]) -> Option<Standing> {
    comments::decided(verdicts).map(|v| Standing {
        state: v.state.clone(),
        by: person(&v.by).to_string(),
        guest: !v.link.is_empty() || v.who.starts_with("guest:"),
        at: v.at,
    })
}

/// What was said of a version on one link.
fn verdicts_on(d: &LoroDoc, version: &str, link: &str) -> Vec<Verdict> {
    let mut all = comments::verdicts(d, version);
    all.retain(|v| v.link == link);
    all
}

/// One comment, to the browser marked `me`.
fn said(c: &Comment, me: &str) -> Value {
    json!({
        "id": c.id,
        "by": person(&c.by),
        "mine": wrote(c, me),
        "member": !is_guest(c),
        "created": c.created,
        "edited": c.edited,
        "body": c.body,
    })
}

/// A thread, to the browser marked `me`.
fn thread(t: &Thread, me: &str, link: &str) -> Value {
    let (at, until, page) = match t.root.anchor {
        Anchor::Time { start_ms, end_ms } => {
            (Some(start_ms), Some(end_ms).filter(|e| *e > start_ms), None)
        }
        Anchor::Region { page, .. } => (None, None, Some(page)),
        _ => (None, None, None),
    };
    let replies: Vec<Value> = t
        .replies
        .iter()
        .filter(|x| !x.deleted)
        .map(|x| said(x, me))
        .collect();
    let mut v = said(&t.root, me);
    v["done"] = json!(t.root.resolved);
    v["version"] = json!(super::revision(link, &t.root.version));
    v["at"] = json!(at);
    v["until"] = json!(until);
    v["page"] = json!(page);
    v["replies"] = json!(replies);
    v
}

/// How much is said of a file on a link.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub(crate) struct Summary {
    /// Threads the link shows.
    pub notes: usize,
    /// Those not done yet.
    pub open: usize,
    /// Where the file's version stands, by what was said on this link.
    pub review: Option<Standing>,
}

#[cfg(test)]
thread_local! {
    pub(super) static SUMMARY_READS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}

/// How much is said of one of a link's files, on that link.
pub(crate) async fn summary(c: &Catalog, r: &Resolved, part: &Part, f: &Found) -> Summary {
    let link = links::id_of(&r.link.token);
    let version = r.version(part, f);
    let with_notes = r.link.comments;
    c.rooms
        .peek(&doc_of(r, part, f), |d| {
            #[cfg(test)]
            SUMMARY_READS.set(SUMMARY_READS.get() + 1);
            let threads = if with_notes {
                shown(d, &link)
            } else {
                Vec::new()
            };
            Summary {
                notes: threads.len(),
                open: threads.iter().filter(|t| !t.root.resolved).count(),
                review: standing(&verdicts_on(d, &version, &link)),
            }
        })
        .await
}

/// The document a file's comments are in.
pub(super) fn doc_of(r: &Resolved, part: &Part, f: &Found) -> String {
    drive_proto::qualify(r.space_of(part), &r.target(part, f).doc_id())
}

// ── the link's side ─────────────────────────────────────────────────────

/// What a link's holder sends: which file, and of the rest what the route
/// asks for.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct Asked {
    part: String,
    path: String,
    /// The comment meant.
    id: String,
    name: String,
    body: String,
    at_ms: Option<i64>,
    until_ms: Option<i64>,
    page: Option<i64>,
    /// The comment answered.
    parent: Option<String>,
    done: bool,
    /// `approved`, `changes`, or "" to take one's own back.
    state: Option<String>,
}

/// What a holder does to a file's notes.
#[derive(Clone, Copy, PartialEq)]
enum Act {
    Note,
    Edit,
    Delete,
    Done,
    Review,
}

type At = UrlPath<(String, String)>;

/// One of a link's files, whoever has it open, and where its notes are.
struct Sheet<'a> {
    c: &'a Catalog,
    r: &'a Resolved,
    f: &'a Found,
    guest: &'a Guest,
    /// The browser's mark on what it writes.
    me: String,
    /// The comments document.
    doc: String,
    /// The file's version now.
    version: String,
    /// The link's id.
    link: String,
    now: i64,
}

impl<'a> Sheet<'a> {
    fn of(
        c: &'a Catalog,
        r: &'a Resolved,
        guest: &'a Guest,
        part: &str,
        path: &str,
    ) -> Result<Sheet<'a>, No> {
        let (part, f) = r.find(part, path).ok_or(MISSING)?;
        Ok(Sheet {
            c,
            r,
            f,
            guest,
            me: guest.key(),
            doc: doc_of(r, part, f),
            version: r.version(part, f),
            link: links::id_of(&r.link.token),
            now: now_ms(),
        })
    }

    async fn act(&self, act: Act, a: &Asked) -> Result<Value, No> {
        match act {
            Act::Review if !self.r.link.approve => Err(APPROVING_OFF),
            Act::Review => self.review(a).await,
            _ if !self.r.link.comments => Err(NOTES_OFF),
            Act::Note => self.note(a).await,
            Act::Edit => self.edit(a).await,
            Act::Delete => self.delete(a).await,
            Act::Done => self.done(a).await,
        }
    }

    async fn peek<T>(&self, f: impl FnOnce(&LoroDoc) -> T) -> T {
        self.c.rooms.peek(&self.doc, f).await
    }

    fn count(&self) -> Result<(), No> {
        if LIMITS.take(&self.link, &self.me, self.now) {
            Ok(())
        } else {
            tracing::warn!(share.space = %self.r.space, share.link = %self.link, "a link was written on too fast");
            Err(TOO_MANY)
        }
    }

    async fn list(&self) -> Value {
        let (threads, verdicts) = self
            .peek(|d| {
                (
                    shown(d, &self.link),
                    verdicts_on(d, &self.version, &self.link),
                )
            })
            .await;
        let threads: Vec<Value> = threads
            .iter()
            .map(|t| thread(t, &self.me, &self.link))
            .collect();
        json!({
            "version": super::revision(&self.link,&self.version),
            "threads": threads,
            "review": standing(&verdicts),
            "can": { "edit_ms": EDIT_MS },
        })
    }

    async fn note(&self, a: &Asked) -> Result<Value, No> {
        let (name, body) = (signed(&a.name)?, worded(&a.body)?);
        let parent = self
            .peek(|d| thread_for(d, &self.link, a.parent.as_deref()))
            .await?;
        self.count()?;
        let (author, by) = (format!("guest:{name}#{}", self.me), kept_name(name));
        let new = New {
            author: &author,
            by: &by,
            body,
            // A reply is where its thread is.
            anchor: match parent {
                Some(_) => Anchor::Whole,
                None => anchor(a.at_ms, a.until_ms, a.page),
            },
            version: &self.version,
            parent: parent.as_deref(),
        };
        let id = self
            .c
            .rooms
            .edit(&self.doc, &by, |d| {
                comments::add_from(d, new, &self.link, self.now)
            })
            .await
            .map_err(unsaved)?
            .map_err(unsaved)?;
        tracing::info!(share.space = %self.r.space, share.link = %self.link, comment.id = %id, comment.reply = parent.is_some(), "a guest commented on a shared file");
        self.tell(What::Note, name).await;
        Ok(json!({ "id": id }))
    }

    async fn edit(&self, a: &Asked) -> Result<Value, No> {
        let body = worded(&a.body)?;
        self.peek(|d| own(d, &self.link, &a.id, &self.me, self.now))
            .await?;
        self.count()?;
        self.c
            .rooms
            .edit(&self.doc, "Guest", |d| {
                comments::edit(d, &a.id, body, self.now)
            })
            .await
            .map_err(unsaved)?
            .map_err(unsaved)?;
        Ok(json!({ "id": a.id }))
    }

    async fn delete(&self, a: &Asked) -> Result<Value, No> {
        self.peek(|d| own(d, &self.link, &a.id, &self.me, self.now))
            .await?;
        self.count()?;
        self.c
            .rooms
            .edit(&self.doc, "Guest", |d| comments::delete(d, &a.id))
            .await
            .map_err(unsaved)?
            .map_err(unsaved)?;
        Ok(json!({ "id": a.id }))
    }

    async fn done(&self, a: &Asked) -> Result<Value, No> {
        let by = self
            .peek(|d| {
                let threads = shown(d, &self.link);
                let there = threads.iter().any(|t| t.root.id == a.id);
                there.then(|| self.signature(&threads))
            })
            .await
            .ok_or(MISSING)?;
        self.count()?;
        self.c
            .rooms
            .edit(&self.doc, &by, |d| {
                comments::resolve(d, &a.id, a.done, &by, self.now)
            })
            .await
            .map_err(unsaved)?
            .map_err(unsaved)?;
        Ok(json!({ "id": a.id, "done": a.done }))
    }

    /// Who this browser is, where they were not asked: as they last signed
    /// on this file, else as the link names them.
    fn signature(&self, threads: &[Thread]) -> String {
        threads
            .iter()
            .flat_map(|t| std::iter::once(&t.root).chain(&t.replies))
            .filter(|c| wrote(c, &self.me))
            .max_by_key(|c| c.created)
            .map(|c| c.by.clone())
            .unwrap_or_else(|| kept_name(guest_name(&self.r.link.to)))
    }

    async fn review(&self, a: &Asked) -> Result<Value, No> {
        let what = match a.state.as_deref() {
            Some("approved") => Some(What::Approved),
            Some("changes") => Some(What::Changes),
            Some("") => None,
            _ => return Err(YES_OR_CHANGES),
        };
        let name = match what {
            Some(_) => signed(&a.name)?,
            None => guest_name(&a.name),
        };
        if what == Some(What::Changes) && !self.peek(|d| asks_something(d, &self.link)).await {
            return Err(SAY_WHAT);
        }
        self.count()?;
        let (who, by) = (format!("guest:{}", self.me), kept_name(name));
        let state = what.map_or("", What::as_str);
        let verdicts = self
            .c
            .rooms
            .edit(&self.doc, &by, |d| {
                comments::say(d, &self.version, &who, &by, &self.link, state, self.now)?;
                Ok::<_, loro::LoroError>(verdicts_on(d, &self.version, &self.link))
            })
            .await
            .map_err(unsaved)?
            .map_err(unsaved)?;
        tracing::info!(share.space = %self.r.space, share.link = %self.link, review.state = state, "a guest reviewed a shared file");
        if let Some(what) = what {
            self.tell(what, name).await;
        }
        Ok(json!(standing(&verdicts)))
    }

    /// Say it to the org: in what came of the link, and in its Inbox.
    async fn tell(&self, what: What, name: &str) {
        let (space, token) = (&self.r.space, &self.r.link.token);
        visits::note(
            self.c,
            space,
            token,
            self.guest,
            what,
            &self.f.path,
            name,
            true,
        )
        .await;
        // Each org has its own Inbox: a file one lends another is told in both.
        let told = format!("{space} {} {}", self.doc, what.as_str());
        if TOLD.first(told, self.now) {
            let line = line(what, name, &self.f.name);
            to_inbox(self.c, space, &line, &kept_name(name)).await;
        }
    }
}

/// The Inbox's line for what someone did.
fn line(what: What, name: &str, file: &str) -> String {
    match what {
        What::Approved => format!("{name} approved {file}"),
        What::Changes => format!("{name} asked for changes on {file}"),
        _ => format!("{name} left a note on {file}"),
    }
}

/// Add a line to an org's Inbox. What it is about is saved already: one
/// that does not get there is only traced.
async fn to_inbox(c: &Catalog, space: &str, title: &str, by: &str) {
    let there = c
        .rooms
        .edit(&drive_spine::spine_doc(space), by, |d| {
            let id = drive_spine::add_task(d, title, "drive", "", by);
            drive_spine::tasks(d).iter().any(|t| t.id == id)
        })
        .await;
    if !there.unwrap_or(false) {
        tracing::warn!(share.space = %space, "the inbox was not told of a guest's note");
    }
}

/// `GET /s/{space}/{token}/comments?part=&path=`: a file's notes, as this
/// link shows them.
pub async fn comments(
    UrlPath((space, token)): At,
    State(c): State<Catalog>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let r = match enter(&c, &space, &token, &headers).await {
        Ok(r) => r,
        Err(shut) => return shut.into_response(),
    };
    let guest = Guest::of(&headers);
    match Sheet::of(&c, &r, &guest, q(&query, "part"), q(&query, "path")) {
        Ok(_) if !r.link.comments => NOTES_OFF.into_response(),
        Ok(s) => quiet(Json(s.list().await).into_response()),
        Err(no) => no.into_response(),
    }
}

/// Do what a link's holder asks, and answer them.
async fn write(c: &Catalog, at: At, headers: &HeaderMap, act: Act, a: &Asked) -> Response {
    let UrlPath((space, token)) = at;
    let r = match enter(c, &space, &token, headers).await {
        Ok(r) => r,
        Err(shut) => return shut.into_response(),
    };
    let guest = Guest::of(headers);
    let done = match Sheet::of(c, &r, &guest, &a.part, &a.path) {
        Ok(s) => s.act(act, a).await,
        Err(no) => Err(no),
    };
    let mut res = match done {
        Ok(v) => quiet(Json(v).into_response()),
        Err(no) => no.into_response(),
    };
    guest.keep(headers, &mut res);
    res
}

/// `POST /s/{space}/{token}/comments`
/// `{part, path, name, body, at_ms?, until_ms?, page?, parent?}`: a note, or
/// a reply; its id.
pub async fn comment(
    at: At,
    State(c): State<Catalog>,
    headers: HeaderMap,
    Json(a): Json<Asked>,
) -> Response {
    write(&c, at, &headers, Act::Note, &a).await
}

/// `POST …/comments/edit` `{part, path, id, body}`: one's own, for a while.
pub async fn edit(
    at: At,
    State(c): State<Catalog>,
    headers: HeaderMap,
    Json(a): Json<Asked>,
) -> Response {
    write(&c, at, &headers, Act::Edit, &a).await
}

/// `POST …/comments/delete` `{part, path, id}`: one's own, for a while.
pub async fn delete(
    at: At,
    State(c): State<Catalog>,
    headers: HeaderMap,
    Json(a): Json<Asked>,
) -> Response {
    write(&c, at, &headers, Act::Delete, &a).await
}

/// `POST …/comments/done` `{part, path, id, done}`: a thread, done or not.
pub async fn done(
    at: At,
    State(c): State<Catalog>,
    headers: HeaderMap,
    Json(a): Json<Asked>,
) -> Response {
    write(&c, at, &headers, Act::Done, &a).await
}

/// `POST …/review` `{part, path, name, state}`: approve the file's version,
/// ask for changes, or take one's own back; where it stands then (`null`:
/// nobody says).
pub async fn review(
    at: At,
    State(c): State<Catalog>,
    headers: HeaderMap,
    Json(a): Json<Asked>,
) -> Response {
    write(&c, at, &headers, Act::Review, &a).await
}

// ── the org's side ──────────────────────────────────────────────────────

/// How many files' notes are read at once.
const READ_AT_ONCE: usize = 16;

/// A project's file, and where its notes are.
struct Noted {
    location: String,
    path: String,
    name: String,
    version: String,
    doc: String,
}

/// `GET /review/{space}/{project}` (a member's): the project's files with
/// notes or a verdict on their version, and how each stands.
pub async fn project(
    UrlPath((space, id)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
) -> Response {
    let all = c
        .rooms
        .peek(&drive_files::space_doc(&space), projects::projects)
        .await;
    let Some(project) = all.into_iter().find(|p| p.id == id) else {
        return No(StatusCode::NOT_FOUND, "There is no such project.").into_response();
    };
    let files = match noted_files(&c, &space, &project).await {
        Ok(files) => files,
        Err(e) => return fail(e).into_response(),
    };
    let rows: Vec<Option<Value>> = futures::stream::iter(files)
        .map(|f| {
            let c = c.clone();
            async move { row(&c, f).await }
        })
        .buffered(READ_AT_ONCE)
        .collect()
        .await;
    let rows: Vec<Value> = rows.into_iter().flatten().collect();
    Json(json!({ "files": rows })).into_response()
}

/// The files of a project's parts that have a comments document, each once
/// (under its most specific part, as a link lists them).
async fn noted_files(c: &Catalog, space: &str, project: &Project) -> turso::Result<Vec<Noted>> {
    let mut parts: Vec<&Part> = project.parts.iter().collect();
    parts.sort_by_key(|p| std::cmp::Reverse(p.path.len()));
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut noted: HashMap<&str, HashSet<String>> = HashMap::new();
    for part in parts {
        let theirs = part.space_in(space);
        if theirs != space && !is_lent(c, space, theirs, project, part).await {
            continue;
        }
        let known = match noted.entry(theirs) {
            Entry::Occupied(e) => e.into_mut(),
            Entry::Vacant(e) => e.insert(comment_docs(c, theirs).await),
        };
        for f in files_of(c, theirs, part).await? {
            if known.contains(&f.doc) && seen.insert(f.doc.clone()) {
                out.push(f);
            }
        }
    }
    Ok(out)
}

/// Whether the org a part's folder is in lends it to the project.
async fn is_lent(c: &Catalog, space: &str, theirs: &str, project: &Project, part: &Part) -> bool {
    c.rooms
        .peek(&drive_files::space_doc(theirs), projects::lends)
        .await
        .iter()
        .any(|l| l.org == space && l.matches(theirs, project, part))
}

/// The ids of an org's comments documents: a project has thousands of files
/// and few of them have notes.
pub(super) async fn comment_docs(c: &Catalog, space: &str) -> HashSet<String> {
    c.rooms
        .sync
        .list(&format!("{space}/comments:"))
        .await
        .into_iter()
        .map(|d| d.id)
        .collect()
}

/// A part's files: a location's by its index, the Drive tree's by the tree.
async fn files_of(c: &Catalog, space: &str, part: &Part) -> turso::Result<Vec<Noted>> {
    let doc = |t: Target| drive_proto::qualify(space, &t.doc_id());
    if part.in_tree() {
        let files = c
            .rooms
            .peek(&drive_files::files_doc(space), |d| {
                tree::files_under(d, &part.path)
            })
            .await;
        return Ok(files
            .into_iter()
            .map(|(path, e)| Noted {
                location: part.location.clone(),
                path,
                name: e.name,
                version: e.hash,
                doc: doc(Target::File(tree::id_string(e.id))),
            })
            .collect());
    }
    let files = c
        .rooms
        .store
        .under(space, &part.location, &part.path)
        .await?;
    Ok(files
        .into_iter()
        .filter(|f| !f.dir)
        .map(|f| Noted {
            doc: doc(Target::Indexed {
                location: f.location.clone(),
                path: f.path.clone(),
            }),
            location: f.location,
            path: f.path,
            name: f.name,
            version: f.sampled,
        })
        .collect())
}

/// One file's row; `None`: nothing is said of it.
async fn row(c: &Catalog, f: Noted) -> Option<Value> {
    let (mut threads, verdicts) = c
        .rooms
        .peek(&f.doc, |d| {
            (comments::threads(d), comments::verdicts(d, &f.version))
        })
        .await;
    threads.retain(|t| !t.root.deleted);
    let review = standing(&verdicts);
    if threads.is_empty() && review.is_none() {
        return None;
    }
    let last = threads
        .iter()
        .flat_map(|t| std::iter::once(&t.root).chain(&t.replies))
        .filter(|c| !c.deleted)
        .max_by_key(|c| c.created);
    Some(json!({
        "location": f.location,
        "path": f.path,
        "name": f.name,
        "notes": threads.len(),
        "open": threads.iter().filter(|t| !t.root.resolved).count(),
        "last": last.map_or(0, |c| c.created),
        "last_by": last.map_or("", |c| person(&c.by)),
        "review": review,
    }))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use axum::Router;
    use axum::body::Body;
    use axum::http::Request;
    use axum::routing::{get, post};
    use drive_files::index::{IndexEntry, LocationIndex};
    use drive_files::links::{Link, Scope};
    use drive_files::space;
    use tower::ServiceExt;

    use super::*;
    use crate::auth::Auth;
    use crate::rooms::Rooms;

    const MIX: &str = "Mixes/Mix v2.wav";
    const LINK: &str = "0123456789abcdef";

    fn note<'a>(author: &'a str, by: &'a str, body: &'a str, parent: Option<&'a str>) -> New<'a> {
        New {
            author,
            by,
            body,
            anchor: Anchor::Whole,
            version: "v1",
            parent,
        }
    }

    // ── the rules ───────────────────────────────────────────────────────

    #[test]
    fn names_are_shown_plain() {
        assert_eq!(guest_name(" Dana (guest) (Guest) "), "Dana");
        assert_eq!(person("Dana (guest)"), "Dana");
        assert_eq!(person("sam@example.com"), "sam");
        assert_eq!(person("Sam"), "Sam");
        assert_eq!(person("Sam <sam@example.com>"), "Sam");
        assert_eq!(person("@example.com"), "Someone");
        assert_eq!(signed("Dana (guest)"), Ok("Dana"));
        for no in ["", "  ", "(guest)", "Da\nna", &"x".repeat(81)] {
            assert_eq!(signed(no), Err(NAME_AND_NOTE), "{no:?}");
        }
        assert_eq!(worded(" Louder "), Ok("Louder"));
        assert_eq!(worded(&"é".repeat(4000)).map(str::len), Ok(8000));
        assert_eq!(worded(&"é".repeat(4001)), Err(NAME_AND_NOTE));
    }

    #[test]
    fn a_note_points_at_a_range_a_moment_a_page_or_the_file() {
        let time = |start_ms, end_ms| Anchor::Time { start_ms, end_ms };
        assert_eq!(
            anchor(Some(45_000), Some(54_000), None),
            time(45_000, 54_000)
        );
        assert_eq!(
            anchor(Some(45_000), Some(45_000), None),
            time(45_000, 45_000)
        );
        assert_eq!(anchor(Some(45_000), Some(3), Some(2)), time(45_000, 45_000));
        assert!(matches!(
            anchor(None, None, Some(2)),
            Anchor::Region { page: 2, .. }
        ));
        assert_eq!(anchor(Some(-1), None, Some(-1)), Anchor::Whole);
        assert_eq!(anchor(None, None, Some(i64::MAX)), Anchor::Whole);
        assert_eq!(anchor(None, Some(9), None), Anchor::Whole);
    }

    #[test]
    fn a_link_shows_its_own_threads_and_those_a_member_lets_it() {
        let d = LoroDoc::new();
        let here = comments::add_from(&d, note("guest:Dana#k", "Dana", "Here", None), LINK, 1);
        let other = comments::add_from(&d, note("guest:Kim#k", "Kim", "There", None), "other", 2);
        let ours = comments::add(&d, note("sam@example.com", "Sam", "Ours", None), 3).unwrap();
        let (here, other) = (here.unwrap(), other.unwrap());
        let ids = |d: &LoroDoc| -> Vec<String> {
            shown(d, LINK).into_iter().map(|t| t.root.id).collect()
        };
        assert_eq!(ids(&d), std::slice::from_ref(&here));
        comments::show(&d, &ours, true).unwrap();
        assert_eq!(ids(&d), [here.clone(), ours.clone()]);
        // A reply belongs to the root of a thread shown; others are not
        // there to answer.
        let reply = note("sam@example.com", "Sam", "Done", Some(&here));
        let reply = comments::add(&d, reply, 4).unwrap();
        assert_eq!(thread_for(&d, LINK, Some(&reply)), Ok(Some(here.clone())));
        assert_eq!(thread_for(&d, LINK, Some(&other)), Err(MISSING));
        assert_eq!(thread_for(&d, LINK, Some("nothing")), Err(MISSING));
        assert_eq!(thread_for(&d, LINK, None), Ok(None));
        comments::delete(&d, &here).unwrap();
        assert_eq!(ids(&d), [ours]);
    }

    #[test]
    fn a_note_is_its_writers_for_fifteen_minutes() {
        let d = LoroDoc::new();
        let id = comments::add_from(&d, note("guest:D#1#k", "D", "Hi", None), LINK, 100).unwrap();
        assert_eq!(own(&d, LINK, &id, "k", 100 + EDIT_MS), Ok(()));
        assert_eq!(own(&d, LINK, &id, "k", 101 + EDIT_MS), Err(TOO_LATE));
        assert_eq!(own(&d, LINK, &id, "1#k", 100), Err(NOT_YOURS));
        assert_eq!(own(&d, LINK, &id, "", 100), Err(NOT_YOURS));
        assert_eq!(own(&d, "other", &id, "k", 100), Err(MISSING));
        comments::delete(&d, &id).unwrap();
        assert_eq!(own(&d, LINK, &id, "k", 100), Err(MISSING));
    }

    #[test]
    fn writes_are_bounded_by_the_minute_and_the_day() {
        let l = Limits::default();
        let take = |who: &str, now: i64| l.take(LINK, who, now);
        assert!((0..10).all(|i| take("phone", i)));
        assert!(!take("phone", 30_000));
        assert!(take("laptop", 30_000));
        assert!(l.take("another link", "phone", 30_000));
        assert!(take("phone", MINUTE_MS));
        // The day: 11 so far, then ten a minute until 300.
        let minute = |m: i64| (0..10).filter(|_| take("phone", m * MINUTE_MS + 1)).count();
        let rest: usize = (2..60).map(minute).sum();
        assert_eq!(rest, 300 - 11);
        assert!(!take("phone", 70 * MINUTE_MS));
        assert!(take("phone", DAY_MS + 1));
        // Everyone on one link together.
        let many = Limits::default();
        let all = (0..100).filter(|i| many.take(LINK, &format!("b{i}"), 5));
        assert_eq!(all.count(), 60);
        assert!(many.take(LINK, "b99", 5 + MINUTE_MS));
    }

    #[test]
    fn the_counts_held_are_bounded() {
        let l = Limits::default();
        for i in 0..COUNTS_MAX / 2 + 3 {
            l.take(&format!("l{i}"), "b", 5);
        }
        assert_eq!(l.counts.lock().unwrap().len(), COUNTS_MAX);
        assert!(!l.take("one more", "b", 6));
        assert!(l.take("one more", "b", 5 + MINUTE_MS));
        assert_eq!(l.counts.lock().unwrap().len(), 2);
    }

    #[test]
    fn several_of_a_kind_in_ten_minutes_are_told_once() {
        let t = Told::default();
        assert!(t.first("mix note".into(), 0));
        assert!(!t.first("mix note".into(), ONE_LINE_MS - 1));
        assert!(t.first("mix approved".into(), 1));
        assert!(t.first("mix note".into(), ONE_LINE_MS));
        assert_eq!(line(What::Note, "Dana", "Mix"), "Dana left a note on Mix");
        assert_eq!(
            line(What::Changes, "Dana", "Mix"),
            "Dana asked for changes on Mix"
        );
    }

    // ── the routes ──────────────────────────────────────────────────────

    /// An org with one project, "Night Drive": a folder of mixes on a
    /// computer, sent on a link.
    struct World {
        c: Catalog,
        app: Router,
        space: String,
        project: String,
        part: String,
        token: String,
    }

    /// Someone's browser.
    #[derive(Default)]
    struct Browser {
        cookie: String,
    }

    async fn index(rooms: &Rooms, space: &str, sampled: &str) {
        let entry = |path: &str| IndexEntry {
            path: path.into(),
            dir: false,
            size: 42,
            mtime: 1,
            sampled: sampled.into(),
        };
        let index = LocationIndex {
            location: "desk".into(),
            root: String::new(),
            built: 1,
            entries: vec![entry(MIX), entry("Mixes/Old.wav")],
        };
        rooms.store.put_index(space, &index).await.unwrap();
    }

    /// Each test has its own org: what the node remembers of links and
    /// Inboxes is by their documents.
    async fn world(dir: &Path, space: &str) -> World {
        let store = crate::store::Store::open(&dir.join("drive.db"))
            .await
            .unwrap();
        let rooms = Arc::new(Rooms::new(store, Auth::new(None)));
        index(&rooms, space, "v1").await;
        let token = format!("{space}-0123456789abcdef0123456789abcdef");
        let (project, part) = rooms
            .edit(&drive_files::space_doc(space), "t", |d| {
                let desk = space::Location {
                    id: "desk".into(),
                    name: "Desk".into(),
                    device: "pc".into(),
                    path: "/srv".into(),
                    volume: String::new(),
                    storage: String::new(),
                    mirror_of: String::new(),
                    index: String::new(),
                    files: 0,
                    bytes: 0,
                    built: 0,
                };
                space::add_location(d, &desk).unwrap();
                let p = projects::add_project(d, "Night Drive", "MusicRecording").unwrap();
                let x = projects::add_part(d, &p, "Mixes", "desk", "Mixes").unwrap();
                projects::add_share_with(d, &token, &p, &[], "Sam", true, true).unwrap();
                (p, x)
            })
            .await
            .unwrap();
        let c = Catalog {
            rooms,
            blobs: drive_files::storage::StorageConfig::Memory.blobs().unwrap(),
            names: Default::default(),
            reports: Default::default(),
        };
        let app = Router::new()
            .route("/s/{space}/{token}/comments", get(comments).post(comment))
            .route("/s/{space}/{token}/comments/edit", post(edit))
            .route("/s/{space}/{token}/comments/delete", post(delete))
            .route("/s/{space}/{token}/comments/done", post(done))
            .route("/s/{space}/{token}/review", post(review))
            .route("/review/{space}/{project}", get(project_route))
            .with_state(c.clone());
        World {
            c,
            app,
            space: space.into(),
            project,
            part,
            token,
        }
    }

    use super::project as project_route;

    impl World {
        async fn ask(&self, b: &mut Browser, req: Request<Body>) -> (StatusCode, Value) {
            let mut req = req;
            if !b.cookie.is_empty() {
                let cookie = b.cookie.parse().unwrap();
                req.headers_mut().insert("cookie", cookie);
            }
            let res = self.app.clone().oneshot(req).await.unwrap();
            let kept = res
                .headers()
                .get_all("set-cookie")
                .iter()
                .filter_map(|v| v.to_str().ok()?.split(';').next())
                .find(|v| v.starts_with("drive_guest="));
            if let Some(kept) = kept {
                b.cookie = kept.to_string();
            }
            let status = res.status();
            let body = axum::body::to_bytes(res.into_body(), 1 << 20)
                .await
                .unwrap();
            (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
        }

        async fn post(&self, b: &mut Browser, what: &str, more: Value) -> (StatusCode, Value) {
            let mut body = json!({ "part": self.part, "path": MIX, "name": "Dana" });
            for (k, v) in more.as_object().unwrap() {
                body[k] = v.clone();
            }
            let req = Request::post(format!("/s/{}/{}/{what}", self.space, self.token))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            self.ask(b, req).await
        }

        async fn list(&self, b: &mut Browser) -> Value {
            let url = format!(
                "/s/{}/{}/comments?part={}&path=Mixes%2FMix%20v2.wav",
                self.space, self.token, self.part
            );
            let (status, v) = self
                .ask(b, Request::get(url).body(Body::empty()).unwrap())
                .await;
            assert_eq!(status, StatusCode::OK, "{v}");
            v
        }

        fn doc(&self) -> String {
            let target = Target::Indexed {
                location: "desk".into(),
                path: MIX.into(),
            };
            format!("{}/{}", self.space, target.doc_id())
        }

        async fn inbox(&self) -> Vec<String> {
            self.c
                .rooms
                .read(&drive_spine::spine_doc(&self.space), drive_spine::tasks)
                .await
                .into_iter()
                .map(|t| t.title)
                .collect()
        }
    }

    #[tokio::test]
    async fn a_holder_writes_replies_and_changes_their_own_words() {
        let dir = tempfile::tempdir().unwrap();
        let w = world(dir.path(), "notes-own").await;
        let (mut dana, mut kim) = (Browser::default(), Browser::default());
        let first = json!({ "body": "Vocal up", "at_ms": 45_000, "until_ms": 54_000 });
        let (s, v) = w.post(&mut dana, "comments", first).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let id = v["id"].as_str().unwrap().to_string();

        // A member answers in the app; Dana answers that.
        let answer =
            w.c.rooms
                .edit(&w.doc(), "sam@example.com", |d| {
                    let new = note("sam@example.com", "sam@example.com", "How much?", Some(&id));
                    comments::add(d, new, now_ms() - 5).unwrap()
                })
                .await
                .unwrap();
        let reply = json!({ "body": "A little", "parent": answer });
        let (s, v) = w.post(&mut dana, "comments", reply).await;
        assert_eq!(s, StatusCode::OK, "{v}");

        let seen = w.list(&mut dana).await;
        assert_eq!(
            seen["version"],
            super::super::revision(&links::id_of(&w.token), "v1")
        );
        assert_eq!(seen["can"]["edit_ms"], 900_000);
        let t = &seen["threads"][0];
        assert_eq!((&t["at"], &t["until"]), (&json!(45_000), &json!(54_000)));
        assert_eq!((&t["by"], &t["mine"]), (&json!("Dana"), &json!(true)));
        assert_eq!(t["member"], false);
        let re = t["replies"].as_array().unwrap();
        assert_eq!(re.len(), 2, "a reply to a reply is in the same thread");
        assert_eq!(
            (&re[0]["by"], &re[0]["member"]),
            (&json!("sam"), &json!(true))
        );
        assert_eq!(
            (&re[1]["mine"], &re[1]["member"]),
            (&json!(true), &json!(false))
        );
        assert_eq!(w.list(&mut kim).await["threads"][0]["mine"], false);

        // Her own words are hers to change, and nobody else's.
        let edit = json!({ "id": id, "body": "Vocal up 1 dB" });
        assert_eq!(
            w.post(&mut dana, "comments/edit", edit.clone()).await.0,
            200
        );
        let (s, v) = w.post(&mut kim, "comments/edit", edit).await;
        assert_eq!((s, &v["error"]), (NOT_YOURS.0, &json!(NOT_YOURS.1)));
        let theirs = json!({ "id": answer });
        assert_eq!(w.post(&mut dana, "comments/delete", theirs).await.0, 403);
        let seen = w.list(&mut dana).await;
        let t = &seen["threads"][0];
        assert_eq!(t["body"], "Vocal up 1 dB");
        assert!(t["edited"].as_i64().unwrap() > 0);

        // Anyone on the link says a thread is done; she takes hers away.
        let is_done = json!({ "id": id, "done": true });
        assert_eq!(w.post(&mut kim, "comments/done", is_done).await.0, 200);
        assert_eq!(w.list(&mut dana).await["threads"][0]["done"], true);
        let gone = json!({ "id": id });
        assert_eq!(w.post(&mut dana, "comments/delete", gone).await.0, 200);
        assert_eq!(w.list(&mut dana).await["threads"], json!([]));
    }

    #[tokio::test]
    async fn the_orgs_notes_are_on_the_link_once_a_member_shows_them() {
        let dir = tempfile::tempdir().unwrap();
        let w = world(dir.path(), "notes-org").await;
        let id =
            w.c.rooms
                .edit(&w.doc(), "sam@example.com", |d| {
                    let new = note("sam@example.com", "Sam", "Invoice sent?", None);
                    comments::add(d, new, 5).unwrap()
                })
                .await
                .unwrap();
        let mut dana = Browser::default();
        assert_eq!(w.list(&mut dana).await["threads"], json!([]));
        let reply = json!({ "body": "Hello", "parent": id });
        assert_eq!(w.post(&mut dana, "comments", reply.clone()).await.0, 404);
        let done = json!({ "id": id, "done": true });
        assert_eq!(w.post(&mut dana, "comments/done", done).await.0, 404);
        w.c.rooms
            .edit(&w.doc(), "sam@example.com", |d| {
                comments::show(d, &id, true).unwrap()
            })
            .await
            .unwrap();
        let seen = w.list(&mut dana).await;
        assert_eq!(seen["threads"][0]["body"], "Invoice sent?");
        assert_eq!(seen["threads"][0]["member"], true);
        assert_eq!(w.post(&mut dana, "comments", reply).await.0, 200);
    }

    async fn allow_approval(w: &World) {
        let link = Link {
            token: w.token.clone(),
            scope: Scope::Project,
            project: w.project.clone(),
            comments: true,
            approve: true,
            ..Link::default()
        };
        w.c.rooms
            .edit(&links::links_doc(&w.space), "t", |d| {
                links::put(d, &link).unwrap()
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_verdict_is_ones_own_and_of_one_version() {
        let dir = tempfile::tempdir().unwrap();
        let w = world(dir.path(), "notes-verdict").await;
        allow_approval(&w).await;
        let (mut dana, mut kim) = (Browser::default(), Browser::default());
        let state = |s: &str| json!({ "state": s });
        let (s, v) = w.post(&mut dana, "review", state("changes")).await;
        assert_eq!((s, &v["error"]), (SAY_WHAT.0, &json!(SAY_WHAT.1)));
        assert_eq!(w.post(&mut dana, "review", state("great")).await.0, 400);
        let unsigned = json!({ "state": "approved", "name": " (guest)" });
        assert_eq!(w.post(&mut dana, "review", unsigned).await.0, 400);

        w.post(&mut dana, "comments", json!({ "body": "Bass is late" }))
            .await;
        let (s, v) = w.post(&mut dana, "review", state("changes")).await;
        assert_eq!((s, &v["state"]), (StatusCode::OK, &json!("changes")), "{v}");
        assert_eq!(v["by"], "Dana");
        // Kim's word does not take Dana's back; Dana's own does.
        let kims = json!({ "state": "approved", "name": "Kim" });
        let (_, v) = w.post(&mut kim, "review", kims).await;
        assert_eq!((&v["state"], &v["by"]), (&json!("changes"), &json!("Dana")));
        let (_, v) = w.post(&mut kim, "review", state("")).await;
        assert_eq!(v["state"], "changes");
        let (_, v) = w.post(&mut dana, "review", state("approved")).await;
        assert_eq!(
            (&v["state"], &v["by"]),
            (&json!("approved"), &json!("Dana"))
        );
        assert_eq!(v["guest"], true);
        assert_eq!(w.list(&mut kim).await["review"]["state"], "approved");

        // The file is mixed again: nobody has said anything of that yet.
        index(&w.c.rooms, &w.space, "v2").await;
        let seen = w.list(&mut dana).await;
        assert_eq!(
            (&seen["version"], &seen["review"]),
            (
                &json!(super::super::revision(&links::id_of(&w.token), "v2")),
                &Value::Null
            )
        );
        assert_eq!(
            seen["threads"][0]["version"],
            super::super::revision(&links::id_of(&w.token), "v1")
        );
        let (s, v) = w.post(&mut dana, "review", state("")).await;
        assert_eq!((s, v), (StatusCode::OK, Value::Null));
    }

    #[tokio::test]
    async fn approving_and_notes_are_what_the_link_allows() {
        let dir = tempfile::tempdir().unwrap();
        let mut w = world(dir.path(), "notes-allowed").await;
        w.token = "notes-allowed-fedcba9876543210fedcba9876543210".into();
        let mut link = Link {
            token: w.token.clone(),
            scope: Scope::Project,
            project: w.project.clone(),
            title: "Night Drive".into(),
            created: 5,
            by: "Sam".into(),
            comments: true,
            ..Link::default()
        };
        let put = async |l: &Link| {
            w.c.rooms
                .edit(&links::links_doc(&w.space), "t", |d| {
                    links::put(d, l).unwrap()
                })
                .await
                .unwrap()
        };
        put(&link).await;
        let mut dana = Browser::default();
        let hello = json!({ "body": "Hello" });
        let approved = json!({ "state": "approved" });
        let (s, v) = w.post(&mut dana, "comments", hello.clone()).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let (s, v) = w.post(&mut dana, "review", approved.clone()).await;
        assert_eq!((s, &v["error"]), (APPROVING_OFF.0, &json!(APPROVING_OFF.1)));
        (link.comments, link.approve) = (false, true);
        put(&link).await;
        assert_eq!(w.post(&mut dana, "comments", hello).await.0, 403);
        assert_eq!(w.post(&mut dana, "review", approved).await.0, 200);
    }

    #[tokio::test]
    async fn notes_come_no_faster_than_ten_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let w = world(dir.path(), "notes-flood").await;
        let mut dana = Browser::default();
        for i in 0..10 {
            let one = json!({ "body": format!("Note {i}") });
            assert_eq!(w.post(&mut dana, "comments", one).await.0, 200, "{i}");
        }
        let (s, v) = w.post(&mut dana, "comments", json!({ "body": "11" })).await;
        assert_eq!((s, &v["error"]), (TOO_MANY.0, &json!(TOO_MANY.1)));
        let seen = w.list(&mut dana).await;
        assert_eq!(seen["threads"].as_array().unwrap().len(), 10);
        // Another browser writes on.
        let mut kim = Browser::default();
        let one = json!({ "body": "Hi", "name": "Kim" });
        assert_eq!(w.post(&mut kim, "comments", one).await.0, 200);
    }

    #[tokio::test]
    async fn the_org_reads_it_in_the_inbox_and_by_project() {
        let dir = tempfile::tempdir().unwrap();
        let w = world(dir.path(), "notes-inbox").await;
        let mut dana = Browser::default();
        for body in ["Louder", "And the bass"] {
            w.post(&mut dana, "comments", json!({ "body": body })).await;
        }
        assert_eq!(w.inbox().await, ["Dana left a note on Mix v2.wav"]);
        let approve = json!({"state": "approved"});
        assert_eq!(
            w.post(&mut dana, "review", approve.clone()).await.0,
            APPROVING_OFF.0
        );
        allow_approval(&w).await;
        assert_eq!(w.post(&mut dana, "review", approve).await.0, StatusCode::OK);
        assert_eq!(
            w.inbox().await,
            ["Dana approved Mix v2.wav", "Dana left a note on Mix v2.wav"]
        );

        let first = w.list(&mut dana).await["threads"][0]["id"].clone();
        w.post(
            &mut dana,
            "comments/done",
            json!({ "id": first, "done": true }),
        )
        .await;
        let url = format!("/review/{}/{}", w.space, w.project);
        let req = Request::get(url).body(Body::empty()).unwrap();
        let (s, v) = w.ask(&mut Browser::default(), req).await;
        assert_eq!(s, StatusCode::OK);
        let files = v["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "only files something is said of: {v}");
        let f = &files[0];
        assert_eq!((&f["path"], &f["location"]), (&json!(MIX), &json!("desk")));
        assert_eq!((&f["notes"], &f["open"]), (&json!(2), &json!(1)));
        assert_eq!(f["last_by"], "Dana");
        assert!(f["last"].as_i64().unwrap() > 0);
        assert_eq!(f["review"]["state"], "approved");
        assert_eq!(f["review"]["guest"], true);
        let none = Request::get(format!("/review/{}/none", w.space));
        let none = none.body(Body::empty()).unwrap();
        assert_eq!(w.ask(&mut Browser::default(), none).await.0, 404);
    }

    #[tokio::test]
    async fn a_projects_tree_files_are_in_its_review_too() {
        let dir = tempfile::tempdir().unwrap();
        let w = world(dir.path(), "notes-tree").await;
        let id =
            w.c.rooms
                .edit(&drive_files::files_doc(&w.space), "t", |d| {
                    let song = tree::mkdir(d, None, "Night Drive").unwrap();
                    let f = tree::create_file(d, Some(song), "Chart.pdf").unwrap();
                    tree::set_content(d, f, 3, &"a".repeat(64)).unwrap();
                    tree::id_string(f)
                })
                .await
                .unwrap();
        w.c.rooms
            .edit(&drive_files::space_doc(&w.space), "t", |d| {
                projects::add_part(d, &w.project, "Charts", projects::TREE, "Night Drive").unwrap()
            })
            .await
            .unwrap();
        let doc = format!("{}/{}", w.space, Target::File(id).doc_id());
        w.c.rooms
            .edit(&doc, "t", |d| {
                let new = note("sam@example.com", "Sam", "Key of D", None);
                comments::add(d, new, 7).unwrap();
                comments::say(d, &"a".repeat(64), "s", "Sam", "", "changes", 8).unwrap()
            })
            .await
            .unwrap();
        let url = format!("/review/{}/{}", w.space, w.project);
        let req = Request::get(url).body(Body::empty()).unwrap();
        let (_, v) = w.ask(&mut Browser::default(), req).await;
        let f = &v["files"][0];
        assert_eq!(
            (&f["location"], &f["path"]),
            (&json!("drive"), &json!("Night Drive/Chart.pdf")),
            "{v}"
        );
        assert_eq!((&f["last"], &f["last_by"]), (&json!(7), &json!("Sam")));
        assert_eq!(
            f["review"],
            json!({ "state": "changes", "by": "Sam", "guest": false, "at": 8 })
        );
    }
}
