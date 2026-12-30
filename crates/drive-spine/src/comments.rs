//! Comments: timestamped, authored, threaded notes on anything Drive keeps
//! (a document, a file, a project), anchored where they belong: a stretch
//! of text, a moment or span of audio or video, a region of an image or a
//! PDF page, or the whole thing. Every app uses this one model, so a mix's
//! review notes, a chart's margin notes and a recipe PDF's markup look and
//! sync the same way.
//!
//! The comments on one thing live in their own document,
//! `comments:<target>` (in the thing's org): live, offline-capable, with
//! its own history. A file's comments remember which version (content hash)
//! they were made on, so a new version shows the old notes as earlier ones;
//! each version can also be approved or sent back, by each person for
//! themselves ([`say`]); where the version stands is everyone's word
//! together ([`decided`]).
//!
//! A file can be sent out by a link, whose holder writes here too. Such a
//! comment names its link ([`Comment::link`]); one written in the org shows
//! on links only once a member lets it ([`Comment::shown`]).
//!
//! Layout: `comments` map: id → { id, parent, author, by, created, edited,
//! body, resolved, resolved_by, resolved_at, deleted, version, link, shown,
//! anchor: { kind, … } }; `verdicts` map: version → who → { state, by, at,
//! link }; `reviews` map: version → { state, by, at }, where the version
//! stands, for a reader that wants only that.
//!
//! Session's notes on a song are these comments: `at` and `until`, seconds
//! from the song's start, are [`Anchor::Time`] in milliseconds; `text` is
//! `body`; `by` { id, name, agent } is `author` and `by` (an agent's id
//! after `agent:`, as a guest's name is after `guest:`); `to` is `parent`;
//! `done` is `resolved`; `written` is `created`. A comment on a file counts
//! from the file's own start: for a file that does not start where the song
//! does, that offset is added on the way to Session and taken off on the
//! way back.

use std::collections::HashMap;

use loro::cursor::{Cursor, Side};
use loro::{LoroDoc, LoroMap, LoroValue, ValueOrContainer};

/// What a comment thread is about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// An app document, by its id within the org (`studio:song:x`).
    Doc(String),
    /// A file of the space's tree, by its tree id (stable through moves).
    File(String),
    /// A file of a location's index: location id and path.
    Indexed { location: String, path: String },
    /// A project of the space's registry.
    Project(String),
}

impl Target {
    /// The comments document for this target (within the org; `use_doc`
    /// adds the org).
    pub fn doc_id(&self) -> String {
        match self {
            Target::Doc(id) => format!("comments:doc:{id}"),
            Target::File(id) => format!("comments:file:{id}"),
            // Paths escaped: a document id keeps '/' for its org.
            Target::Indexed { location, path } => {
                format!("comments:loc:{location}:{}", escape(path))
            }
            Target::Project(id) => format!("comments:project:{id}"),
        }
    }
}

fn escape(path: &str) -> String {
    path.replace('%', "%25").replace('/', "%2F")
}

/// Where in the thing a comment points.
#[derive(Clone, Debug, PartialEq)]
pub enum Anchor {
    /// The whole thing.
    Whole,
    /// A stretch of text in the target document's text container: two
    /// encoded Loro cursors, which follow the text as it is edited.
    Text {
        container: String,
        start: String,
        end: String,
        quote: String,
    },
    /// A moment (`end_ms` == `start_ms`) or span of audio or video.
    Time { start_ms: i64, end_ms: i64 },
    /// A region of an image or a PDF page, in fractions of its size (0..1).
    Region {
        page: i64,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
    },
}

/// One comment (a thread's first comment has no parent).
#[derive(Clone, Debug, PartialEq)]
pub struct Comment {
    pub id: String,
    /// The comment it answers ("": it starts a thread).
    pub parent: String,
    /// Who: their email (signed in), or `guest:` and a name (whoever holds
    /// a link; `#` and their browser's mark after it).
    pub author: String,
    /// How to show them.
    pub by: String,
    /// Milliseconds since the epoch.
    pub created: i64,
    /// When the text was last edited (0: never).
    pub edited: i64,
    pub body: String,
    pub resolved: bool,
    pub resolved_by: String,
    pub resolved_at: i64,
    pub deleted: bool,
    /// The file version (content hash) it was made on, if a file.
    pub version: String,
    /// The link it was written on (its id, never its token); empty: in the
    /// org.
    pub link: String,
    /// A member lets links show it (a thread's first comment says it for
    /// the whole thread).
    pub shown: bool,
    /// Whether links show it was never said: it is from before comments
    /// kept that.
    pub unsaid: bool,
    pub anchor: Anchor,
}

/// A thread: a comment and its replies, oldest first.
#[derive(Clone, Debug, PartialEq)]
pub struct Thread {
    pub root: Comment,
    pub replies: Vec<Comment>,
}

/// Where a version stands in review.
#[derive(Clone, Debug, PartialEq)]
pub struct Review {
    pub version: String,
    /// `approved` or `changes`.
    pub state: String,
    pub by: String,
    pub at: i64,
}

/// One person's word on a version: their latest, in place of any before.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    /// Their email (signed in), or `guest:` and their browser's mark.
    pub who: String,
    /// `approved` or `changes`.
    pub state: String,
    /// How to show them.
    pub by: String,
    pub at: i64,
    /// The link it was given on (its id); empty: in the org.
    pub link: String,
}

fn s(m: &LoroMap, k: &str) -> String {
    match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::String(v))) => v.to_string(),
        _ => String::new(),
    }
}

fn n(m: &LoroMap, k: &str) -> i64 {
    match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::I64(v))) => v,
        Some(ValueOrContainer::Value(LoroValue::Double(v))) => v as i64,
        _ => 0,
    }
}

fn f(m: &LoroMap, k: &str) -> f64 {
    match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::Double(v))) => v,
        Some(ValueOrContainer::Value(LoroValue::I64(v))) => v as f64,
        _ => 0.0,
    }
}

fn b(m: &LoroMap, k: &str) -> bool {
    matches!(
        m.get(k),
        Some(ValueOrContainer::Value(LoroValue::Bool(true)))
    )
}

fn child(m: &LoroMap, k: &str) -> Option<LoroMap> {
    match m.get(k) {
        Some(ValueOrContainer::Container(c)) => c.into_map().ok(),
        _ => None,
    }
}

/// Time-ordered and unique across devices: the millisecond, this client's
/// Loro peer and its next op counter.
fn new_id(doc: &LoroDoc, now: i64) -> String {
    let peer = doc.peer_id();
    let counter =
        doc.oplog_vv().get(&peer).copied().unwrap_or(0) + doc.get_pending_txn_len() as i32;
    format!("c{now:x}-{peer:x}-{counter:x}")
}

fn put_anchor(m: &LoroMap, a: &Anchor) -> loro::LoroResult<()> {
    let am = m.ensure_mergeable_map("anchor")?;
    match a {
        Anchor::Whole => {
            am.insert("kind", "whole")?;
        }
        Anchor::Text {
            container,
            start,
            end,
            quote,
        } => {
            am.insert("kind", "text")?;
            am.insert("container", container.as_str())?;
            am.insert("start", start.as_str())?;
            am.insert("end", end.as_str())?;
            am.insert("quote", quote.as_str())?;
        }
        Anchor::Time { start_ms, end_ms } => {
            am.insert("kind", "time")?;
            am.insert("start_ms", *start_ms)?;
            am.insert("end_ms", *end_ms)?;
        }
        Anchor::Region { page, x, y, w, h } => {
            am.insert("kind", "region")?;
            am.insert("page", *page)?;
            am.insert("x", *x)?;
            am.insert("y", *y)?;
            am.insert("w", *w)?;
            am.insert("h", *h)?;
        }
    }
    Ok(())
}

fn read_anchor(m: &LoroMap) -> Anchor {
    let Some(a) = child(m, "anchor") else {
        return Anchor::Whole;
    };
    match s(&a, "kind").as_str() {
        "text" => Anchor::Text {
            container: s(&a, "container"),
            start: s(&a, "start"),
            end: s(&a, "end"),
            quote: s(&a, "quote"),
        },
        "time" => Anchor::Time {
            start_ms: n(&a, "start_ms"),
            end_ms: n(&a, "end_ms"),
        },
        "region" => Anchor::Region {
            page: n(&a, "page"),
            x: f(&a, "x"),
            y: f(&a, "y"),
            w: f(&a, "w"),
            h: f(&a, "h"),
        },
        _ => Anchor::Whole,
    }
}

/// What a new comment says and where.
#[derive(Clone, Debug)]
pub struct New<'a> {
    pub author: &'a str,
    pub by: &'a str,
    pub body: &'a str,
    pub anchor: Anchor,
    pub version: &'a str,
    /// The comment it answers, if a reply (a reply takes its thread's anchor).
    pub parent: Option<&'a str>,
}

/// Add a comment (or a reply); returns its id. `now`: milliseconds.
pub fn add(doc: &LoroDoc, c: New, now: i64) -> loro::LoroResult<String> {
    let id = new_id(doc, now);
    let m = doc.get_map("comments").ensure_mergeable_map(&id)?;
    m.insert("id", id.as_str())?;
    m.insert("parent", c.parent.unwrap_or(""))?;
    m.insert("author", c.author)?;
    m.insert("by", c.by)?;
    m.insert("created", now)?;
    m.insert("body", c.body)?;
    m.insert("version", c.version)?;
    m.insert("shown", false)?;
    put_anchor(&m, &c.anchor)?;
    Ok(id)
}

/// [`add`], by whoever holds a link: `link` is its id, never its token.
pub fn add_from(doc: &LoroDoc, c: New, link: &str, now: i64) -> loro::LoroResult<String> {
    let id = add(doc, c, now)?;
    if !link.is_empty()
        && let Some(m) = comment_map(doc, &id)
    {
        m.insert("link", link)?;
    }
    Ok(id)
}

fn comment_map(doc: &LoroDoc, id: &str) -> Option<LoroMap> {
    child(&doc.get_map("comments"), id)
}

/// Change a comment's text (its author, in the app).
pub fn edit(doc: &LoroDoc, id: &str, body: &str, now: i64) -> loro::LoroResult<()> {
    if let Some(m) = comment_map(doc, id) {
        m.insert("body", body)?;
        m.insert("edited", now)?;
    }
    Ok(())
}

/// Resolve a thread (or reopen it).
pub fn resolve(doc: &LoroDoc, id: &str, on: bool, by: &str, now: i64) -> loro::LoroResult<()> {
    if let Some(m) = comment_map(doc, id) {
        m.insert("resolved", on)?;
        m.insert("resolved_by", if on { by } else { "" })?;
        m.insert("resolved_at", if on { now } else { 0 })?;
    }
    Ok(())
}

/// Let links show a thread written in the org (by its first comment), or
/// keep it in the org again.
pub fn show(doc: &LoroDoc, id: &str, on: bool) -> loro::LoroResult<()> {
    if let Some(m) = comment_map(doc, id) {
        m.insert("shown", on)?;
    }
    Ok(())
}

/// The threads of a file from before comments kept whether links show them,
/// which nobody has decided on since ([`show`] decides).
pub fn unsaid(threads: &[Thread]) -> impl Iterator<Item = &Thread> {
    threads.iter().filter(|t| {
        let kept = !t.root.deleted || t.replies.iter().any(|r| !r.deleted);
        t.root.unsaid && t.root.link.is_empty() && kept
    })
}

/// Delete a comment (its replies stay readable under "deleted").
pub fn delete(doc: &LoroDoc, id: &str) -> loro::LoroResult<()> {
    if let Some(m) = comment_map(doc, id) {
        m.insert("deleted", true)?;
        m.insert("body", "")?;
    }
    Ok(())
}

fn read(m: &LoroMap) -> Comment {
    Comment {
        id: s(m, "id"),
        parent: s(m, "parent"),
        author: s(m, "author"),
        by: s(m, "by"),
        created: n(m, "created"),
        edited: n(m, "edited"),
        body: s(m, "body"),
        resolved: b(m, "resolved"),
        resolved_by: s(m, "resolved_by"),
        resolved_at: n(m, "resolved_at"),
        deleted: b(m, "deleted"),
        version: s(m, "version"),
        link: s(m, "link"),
        shown: b(m, "shown"),
        unsaid: m.get("shown").is_none(),
        anchor: read_anchor(m),
    }
}

/// Every comment, oldest first.
pub fn all(doc: &LoroDoc) -> Vec<Comment> {
    let map = doc.get_map("comments");
    let mut out: Vec<Comment> = map
        .keys()
        .filter_map(|k| child(&map, &k))
        .map(|m| read(&m))
        .filter(|c| !c.id.is_empty())
        .collect();
    out.sort_by(|a, b| (a.created, &a.id).cmp(&(b.created, &b.id)));
    out
}

/// Threads and their replies, oldest first. A reply with a missing parent
/// starts its own thread. A cycle uses the first parent encountered twice.
pub fn threads(doc: &LoroDoc) -> Vec<Thread> {
    let all = all(doc);
    let roots = thread_roots(&all);
    let mut replies: HashMap<usize, Vec<Comment>> = HashMap::new();
    let mut threads = Vec::new();
    for (index, (comment, root)) in all.into_iter().zip(roots).enumerate() {
        if index == root {
            threads.push((index, comment));
        } else {
            replies.entry(root).or_default().push(comment);
        }
    }
    threads
        .into_iter()
        .map(|(index, root)| Thread {
            root,
            replies: replies.remove(&index).unwrap_or_default(),
        })
        .collect()
}

fn thread_roots(comments: &[Comment]) -> Vec<usize> {
    let by_id: HashMap<_, _> = comments
        .iter()
        .enumerate()
        .map(|(index, comment)| (comment.id.as_str(), index))
        .collect();
    let mut roots = vec![None; comments.len()];
    let mut seen_from = vec![None; comments.len()];
    let mut path = Vec::new();
    for start in 0..comments.len() {
        let mut index = start;
        let root = loop {
            if let Some(root) = roots[index] {
                break root;
            }
            if seen_from[index] == Some(start) {
                break index;
            }
            seen_from[index] = Some(start);
            path.push(index);
            let Some(&parent) = by_id.get(comments[index].parent.as_str()) else {
                break index;
            };
            index = parent;
        };
        for index in path.drain(..) {
            roots[index] = Some(root);
        }
    }
    roots
        .into_iter()
        .map(|root| root.expect("thread root"))
        .collect()
}

/// Mark a version approved or needing changes (`state`: `approved`,
/// `changes`, or "" to clear), as one state for everyone. [`say`] keeps it
/// in step with what each person said.
pub fn set_review(
    doc: &LoroDoc,
    version: &str,
    state: &str,
    by: &str,
    now: i64,
) -> loro::LoroResult<()> {
    let reviews = doc.get_map("reviews");
    if state.is_empty() {
        if reviews.get(version).is_some() {
            reviews.delete(version)?;
        }
        return Ok(());
    }
    let m = reviews.ensure_mergeable_map(version)?;
    m.insert("state", state)?;
    m.insert("by", by)?;
    m.insert("at", now)?;
    Ok(())
}

pub fn reviews(doc: &LoroDoc) -> Vec<Review> {
    let map = doc.get_map("reviews");
    let mut out: Vec<Review> = map
        .keys()
        .filter_map(|k| {
            child(&map, &k).map(|m| Review {
                version: k.to_string(),
                state: s(&m, "state"),
                by: s(&m, "by"),
                at: n(&m, "at"),
            })
        })
        .collect();
    out.sort_by_key(|r| r.at);
    out
}

fn put_verdict(of: &LoroMap, v: &Verdict) -> loro::LoroResult<()> {
    let m = of.ensure_mergeable_map(&v.who)?;
    m.insert("state", v.state.as_str())?;
    m.insert("by", v.by.as_str())?;
    m.insert("at", v.at)?;
    m.insert("link", v.link.as_str())
}

fn read_verdicts(of: &LoroMap) -> Vec<Verdict> {
    of.keys()
        .filter_map(|who| {
            child(of, &who).map(|m| Verdict {
                state: s(&m, "state"),
                by: s(&m, "by"),
                at: n(&m, "at"),
                link: s(&m, "link"),
                who: who.to_string(),
            })
        })
        .collect()
}

/// What each person last said of a version, oldest first. A version whose
/// record is only its review (`reviews`, all that was kept before) reads as
/// the word of whoever that names.
pub fn verdicts(doc: &LoroDoc, version: &str) -> Vec<Verdict> {
    let mut out = child(&doc.get_map("verdicts"), version)
        .map(|m| read_verdicts(&m))
        .unwrap_or_default();
    if let Some(r) = reviews(doc).into_iter().find(|r| r.version == version)
        && out.iter().all(|v| v.at < r.at)
    {
        out.retain(|v| v.who != r.by);
        out.push(Verdict {
            who: r.by.clone(),
            state: r.state,
            by: r.by,
            at: r.at,
            link: String::new(),
        });
    }
    out.sort_by(|a, b| (a.at, &a.who).cmp(&(b.at, &b.who)));
    out
}

/// Where a version stands by everyone's word: `changes` while anyone asks
/// for them, else `approved` once anyone approved. The newest verdict that
/// makes it so.
pub fn decided(verdicts: &[Verdict]) -> Option<&Verdict> {
    let newest = |state: &str| {
        verdicts
            .iter()
            .filter(|v| v.state == state)
            .max_by_key(|v| v.at)
    };
    newest("changes").or_else(|| newest("approved"))
}

/// Say what `who` thinks of a version (`state`: `approved`, `changes`, or
/// "" to take back what they said); what others said stays. `by`: how to
/// show them. `link`: the link's id when its holder says it, else "".
pub fn say(
    doc: &LoroDoc,
    version: &str,
    who: &str,
    by: &str,
    link: &str,
    state: &str,
    now: i64,
) -> loro::LoroResult<()> {
    let of = doc.get_map("verdicts").ensure_mergeable_map(version)?;
    let kept = read_verdicts(&of);
    for v in verdicts(doc, version) {
        if !kept.contains(&v) {
            put_verdict(&of, &v)?;
        }
    }
    if !state.is_empty() {
        let v = Verdict {
            who: who.into(),
            state: state.into(),
            by: by.into(),
            at: now,
            link: link.into(),
        };
        put_verdict(&of, &v)?;
    } else if of.get(who).is_some() {
        of.delete(who)?;
    }
    let all = read_verdicts(&of);
    match decided(&all) {
        Some(v) => set_review(doc, version, &v.state, &v.by, v.at),
        None => set_review(doc, version, "", "", now),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// An anchor on characters `start..end` of the target document's text
/// container `container` (by root name), which keeps pointing at the same
/// words as the text around them changes.
pub fn text_anchor(target: &LoroDoc, container: &str, start: usize, end: usize) -> Option<Anchor> {
    let text = target.get_text(container);
    let len = text.len_unicode();
    let (start, end) = (start.min(len), end.min(len).max(start.min(len)));
    let a = text.get_cursor(start, Side::Right)?;
    let z = text.get_cursor(end, Side::Left)?;
    let quote: String = text
        .to_string()
        .chars()
        .skip(start)
        .take(end - start)
        .collect();
    Some(Anchor::Text {
        container: container.into(),
        start: hex(&a.encode()),
        end: hex(&z.encode()),
        quote,
    })
}

/// Where a text anchor is now in the target document (`None`: its text is
/// gone).
pub fn text_range(target: &LoroDoc, anchor: &Anchor) -> Option<(usize, usize)> {
    let Anchor::Text { start, end, .. } = anchor else {
        return None;
    };
    let pos = |enc: &str| -> Option<usize> {
        let c = Cursor::decode(&unhex(enc)?).ok()?;
        Some(target.get_cursor_pos(&c).ok()?.current.pos)
    };
    let (a, z) = (pos(start)?, pos(end)?);
    Some((a.min(z), a.max(z)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new<'a>(body: &'a str, anchor: Anchor, parent: Option<&'a str>) -> New<'a> {
        New {
            author: "cody@example.com",
            by: "Cody",
            body,
            anchor,
            version: "v1",
            parent,
        }
    }

    #[test]
    fn a_reply_cycle_remains_visible() {
        let doc = LoroDoc::new();
        let first = add(&doc, new("First", Anchor::Whole, None), 1).unwrap();
        let second = add(&doc, new("Second", Anchor::Whole, Some(&first)), 2).unwrap();
        comment_map(&doc, &first)
            .unwrap()
            .insert("parent", second.as_str())
            .unwrap();

        let threads = threads(&doc);
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].root.id, first);
        assert_eq!(threads[0].replies.len(), 1);
        assert_eq!(threads[0].replies[0].id, second);
    }

    #[test]
    fn threads_replies_resolve_and_reviews() {
        let d = LoroDoc::new();
        let a = add(
            &d,
            new(
                "Vocal too loud at the chorus",
                Anchor::Time {
                    start_ms: 74_000,
                    end_ms: 81_500,
                },
                None,
            ),
            1_000,
        )
        .unwrap();
        let r = add(
            &d,
            new("Pulled it down 1.5 dB", Anchor::Whole, Some(&a)),
            2_000,
        )
        .unwrap();
        let nested = add(&d, new("Sounds good", Anchor::Whole, Some(&r)), 2_500).unwrap();
        let b = add(
            &d,
            new(
                "Love the intro",
                Anchor::Time {
                    start_ms: 0,
                    end_ms: 0,
                },
                None,
            ),
            3_000,
        )
        .unwrap();
        resolve(&d, &a, true, "client@example.com", 4_000).unwrap();
        edit(&d, &b, "Love the intro!", 5_000).unwrap();
        set_review(&d, "v1", "changes", "client@example.com", 6_000).unwrap();
        set_review(&d, "v2", "approved", "client@example.com", 7_000).unwrap();
        d.commit();

        let t = threads(&d);
        assert_eq!(t.len(), 2);
        assert_eq!(
            t[0].root.anchor,
            Anchor::Time {
                start_ms: 74_000,
                end_ms: 81_500
            }
        );
        assert!(t[0].root.resolved);
        assert_eq!(
            t[0].replies
                .iter()
                .map(|reply| &reply.id)
                .collect::<Vec<_>>(),
            [&r, &nested]
        );
        assert_eq!(t[1].root.body, "Love the intro!");
        assert_eq!(t[1].root.edited, 5_000);
        assert_eq!(
            reviews(&d)
                .iter()
                .map(|r| r.state.as_str())
                .collect::<Vec<_>>(),
            ["changes", "approved"]
        );
    }

    #[test]
    fn a_comment_from_before_links_kept_to_their_own_is_undecided() {
        let d = LoroDoc::new();
        let old = add(&d, new("Louder", Anchor::Whole, None), 1).unwrap();
        comment_map(&d, &old).unwrap().delete("shown").unwrap();
        add(&d, new("New", Anchor::Whole, None), 2).unwrap();
        add_from(&d, new("On it", Anchor::Whole, None), "link-1", 3).unwrap();
        let undecided = |d: &LoroDoc| -> Vec<String> {
            unsaid(&threads(d)).map(|t| t.root.id.clone()).collect()
        };
        assert_eq!(undecided(&d), [old.as_str()]);
        show(&d, &old, false).unwrap();
        assert!(undecided(&d).is_empty());
    }

    #[test]
    fn a_comment_keeps_its_link_and_whether_links_show_it() {
        let d = LoroDoc::new();
        let sent = add_from(&d, new("Louder", Anchor::Whole, None), "link-1", 1).unwrap();
        let ours = add(&d, new("Check the bass", Anchor::Whole, None), 2).unwrap();
        show(&d, &ours, true).unwrap();
        d.commit();
        let copy = LoroDoc::new();
        copy.import(&d.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        let read: Vec<_> = all(&copy)
            .into_iter()
            .map(|c| (c.id, c.link, c.shown))
            .collect();
        assert_eq!(
            read,
            [
                (sent, "link-1".into(), false),
                (ours.clone(), String::new(), true)
            ]
        );
        show(&d, &ours, false).unwrap();
        assert!(!all(&d)[1].shown);
    }

    #[test]
    fn a_comment_without_the_newer_fields_reads_as_one_of_the_orgs() {
        let d = LoroDoc::new();
        let id = add(&d, new("From before", Anchor::Whole, None), 1).unwrap();
        let m = comment_map(&d, &id).unwrap();
        m.delete("shown").unwrap();
        assert!(m.get("link").is_none() && m.get("shown").is_none());
        let c = all(&d).remove(0);
        assert_eq!((c.link.as_str(), c.shown), ("", false));
        assert_eq!((c.body.as_str(), c.version.as_str()), ("From before", "v1"));
    }

    fn stands(d: &LoroDoc, version: &str) -> Option<(String, String, i64)> {
        let all = verdicts(d, version);
        let one = decided(&all).map(|v| (v.state.clone(), v.by.clone(), v.at));
        let kept = reviews(d)
            .into_iter()
            .find(|r| r.version == version)
            .map(|r| (r.state, r.by, r.at));
        assert_eq!(one, kept, "the review is in step with the verdicts");
        one
    }

    fn state(s: &str, by: &str, at: i64) -> Option<(String, String, i64)> {
        Some((s.into(), by.into(), at))
    }

    #[test]
    fn a_version_stands_where_everyones_latest_word_puts_it() {
        let d = LoroDoc::new();
        say(&d, "v1", "guest:a", "Dana", "l1", "approved", 10).unwrap();
        assert_eq!(stands(&d, "v1"), state("approved", "Dana", 10));
        say(&d, "v1", "sam@example.com", "Sam", "", "changes", 20).unwrap();
        assert_eq!(stands(&d, "v1"), state("changes", "Sam", 20));
        // Dana's newer word does not speak for Sam.
        say(&d, "v1", "guest:a", "Dana", "l1", "approved", 30).unwrap();
        assert_eq!(stands(&d, "v1"), state("changes", "Sam", 20));
        assert_eq!(verdicts(&d, "v1").len(), 2);
        // Sam takes theirs back: Dana's stands again, on its own link.
        say(&d, "v1", "sam@example.com", "Sam", "", "", 40).unwrap();
        assert_eq!(stands(&d, "v1"), state("approved", "Dana", 30));
        assert_eq!(verdicts(&d, "v1")[0].link, "l1");
        // Another version is its own.
        assert_eq!(stands(&d, "v2"), None);
        say(&d, "v1", "guest:a", "Dana", "l1", "", 50).unwrap();
        assert_eq!(stands(&d, "v1"), None);
        assert!(reviews(&d).is_empty());
    }

    #[test]
    fn a_review_from_before_verdicts_is_its_persons_word() {
        let d = LoroDoc::new();
        set_review(&d, "v1", "approved", "sam@example.com", 5).unwrap();
        let v = verdicts(&d, "v1");
        assert_eq!(v.len(), 1);
        assert_eq!(
            (v[0].who.as_str(), v[0].state.as_str(), v[0].at),
            ("sam@example.com", "approved", 5)
        );
        // It is kept when someone else speaks, and is still Sam's to change.
        say(&d, "v1", "guest:a", "Dana", "l1", "changes", 6).unwrap();
        assert_eq!(verdicts(&d, "v1").len(), 2);
        assert_eq!(stands(&d, "v1"), state("changes", "Dana", 6));
        say(&d, "v1", "sam@example.com", "Sam", "", "changes", 7).unwrap();
        assert_eq!(verdicts(&d, "v1").len(), 2);
        assert_eq!(stands(&d, "v1"), state("changes", "Sam", 7));
        // An app that writes only the review is heard too.
        set_review(&d, "v1", "approved", "kim@example.com", 8).unwrap();
        assert_eq!(verdicts(&d, "v1").len(), 3);
    }

    #[test]
    fn a_text_anchor_follows_its_words() {
        let page = LoroDoc::new();
        page.get_text("body")
            .insert(0, "Grace that taught my heart to fear")
            .unwrap();
        let anchor = text_anchor(&page, "body", 11, 17).unwrap(); // "taught"
        // Someone edits before and inside the line.
        page.get_text("body").insert(0, "Amazing ").unwrap();
        page.get_text("body").insert(8, "'Twas ").unwrap();
        let (s, e) = text_range(&page, &anchor).unwrap();
        let text = page.get_text("body").to_string();
        assert_eq!(
            text.chars().skip(s).take(e - s).collect::<String>(),
            "taught"
        );
        if let Anchor::Text { quote, .. } = &anchor {
            assert_eq!(quote, "taught");
        }
    }

    #[test]
    fn two_devices_comment_at_once() {
        let a = LoroDoc::new();
        let b = LoroDoc::new();
        add(&a, new("from the laptop", Anchor::Whole, None), 10).unwrap();
        add(
            &b,
            new(
                "from the phone",
                Anchor::Region {
                    page: 2,
                    x: 0.1,
                    y: 0.2,
                    w: 0.3,
                    h: 0.1,
                },
                None,
            ),
            11,
        )
        .unwrap();
        a.commit();
        b.commit();
        a.import(&b.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        b.import(&a.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        assert_eq!(threads(&a).len(), 2);
        assert_eq!(threads(&a), threads(&b));
    }
}
