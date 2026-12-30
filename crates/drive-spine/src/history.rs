//! History: who changed a document, and when. Every Drive client records a
//! timestamp on each change (seconds) and puts its author in the change's
//! message (the signed-in person's email, or the device or guest name);
//! edits a minute apart or closer are one change, so the history reads
//! like a log, not a keystroke stream.
//!
//! Older changes (from before timestamps were recorded) have time 0 and no
//! author.
//!
//! [`History`] reads them newest first, a slice at a time, into
//! [`Sitting`]s: what one person did in one go. A sitting can be looked at
//! ([`History::look`]) and the document made to read as it did when it
//! ended ([`restore`]), which is one more edit: nothing that was recorded
//! is ever taken away or rewritten.

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use loro::{ExportMode, Frontiers, ID, LoroDoc, LoroResult, VersionVector};

mod look;
pub use look::{Did, Line, Look, Mark, Piece};

/// Edits this close together (seconds) by the same client are one change.
pub const MERGE_SECS: i64 = 60;

/// Get a document ready to record history: timestamps on, a minute's
/// grouping, and its author for the next change.
pub fn prepare(doc: &LoroDoc, author: &str) {
    doc.set_record_timestamp(true);
    doc.set_change_merge_interval(MERGE_SECS);
    doc.set_next_commit_message(author);
}

/// Commit with the author on the change (and on the next one).
pub fn commit(doc: &LoroDoc, author: &str) {
    doc.set_next_commit_message(author);
    doc.commit();
    doc.set_next_commit_message(author);
}

/// One change: when, who, from which client (peer), how many operations.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub id: ID,
    pub lamport: u32,
    /// Seconds since the epoch; 0 when it was not recorded.
    pub when: i64,
    /// The author it was committed with; empty when unknown.
    pub who: String,
    pub ops: usize,
}

/// The change that holds an operation.
fn change_at(doc: &LoroDoc, id: ID) -> Option<Change> {
    let meta = doc.get_change(id)?;
    Some(Change {
        id: meta.id,
        lamport: meta.lamport,
        when: meta.timestamp,
        who: meta.message.as_deref().unwrap_or_default().to_string(),
        ops: meta.len,
    })
}

/// Every change in the document, oldest first.
pub fn changes(doc: &LoroDoc) -> Vec<Change> {
    let vv = doc.oplog_vv();
    let mut out = Vec::new();
    for (peer, end) in vv.iter() {
        let mut counter = 0;
        while counter < *end {
            let Some(change) = change_at(doc, ID::new(*peer, counter)) else {
                break;
            };
            counter = change.id.counter + change.ops as i32;
            out.push(change);
        }
    }
    out.sort_by_key(|c| (c.when, c.lamport));
    out
}

/// Changes by one person with a longer pause (seconds) than this between
/// them are two sittings.
pub const SITTING_SECS: i64 = 15 * 60;

/// What one person did in one go. Two people writing at once each have
/// their own, side by side in time.
#[derive(Clone, Debug, PartialEq)]
pub struct Sitting {
    /// Its first change: the same however much is added to it later.
    pub first: ID,
    /// As [`Change::who`].
    pub who: String,
    /// Its first and last change, seconds since the epoch (0: not recorded).
    pub from: i64,
    pub to: i64,
    /// How many changes.
    pub changes: usize,
    /// Which of the changes read are its own, as positions counted from the
    /// newest: one range, or several when others wrote in between.
    runs: Vec<Range<usize>>,
}

/// A document's history, read from its newest change back, as far as
/// somebody asks.
///
/// Every change comes after all it was made on top of (its lamport time is
/// larger), so the changes older than any point here are a version of the
/// document, also when several people wrote at once and whatever their
/// clocks said.
///
/// Cost: [`History::of`] looks up one change per client that ever wrote,
/// [`History::read`] one per change asked for; neither copies the document.
#[derive(Clone, Debug)]
pub struct History {
    /// The version it was opened at.
    top: VersionVector,
    /// Each client's newest change not read yet, by when it was made.
    next: BTreeMap<(u32, u64), Change>,
    /// The changes read, newest first.
    read: Vec<ID>,
    /// When the last change read was made.
    reached: i64,
    sittings: Vec<Sitting>,
    /// The sitting each person's next older change may belong to.
    open: HashMap<String, usize>,
}

impl History {
    /// The document's history as of now, nothing read yet.
    pub fn of(doc: &LoroDoc) -> History {
        let top = doc.oplog_vv();
        let next = top
            .iter()
            .filter(|(_, end)| **end > 0)
            .filter_map(|(peer, end)| change_at(doc, ID::new(*peer, *end - 1)))
            .map(|c| ((c.lamport, c.id.peer), c))
            .collect();
        History {
            top,
            next,
            read: Vec::new(),
            reached: i64::MAX,
            sittings: Vec::new(),
            open: HashMap::new(),
        }
    }

    /// Read up to `changes` more, older ones.
    pub fn read(&mut self, doc: &LoroDoc, changes: usize) {
        for _ in 0..changes {
            let Some((_, change)) = self.next.pop_last() else {
                return;
            };
            if change.id.counter > 0
                && let Some(older) = change_at(doc, ID::new(change.id.peer, change.id.counter - 1))
            {
                self.next.insert((older.lamport, older.id.peer), older);
            }
            self.take(change);
        }
    }

    /// Put a change, older than all before it, into its person's sitting.
    fn take(&mut self, c: Change) {
        let at = self.read.len();
        self.read.push(c.id);
        self.reached = c.when;
        let same = self.open.get(&c.who).copied().filter(|i| {
            let s = &self.sittings[*i];
            c.when >= s.from - SITTING_SECS && c.when <= s.to + SITTING_SECS
        });
        let Some(i) = same else {
            self.open.insert(c.who.clone(), self.sittings.len());
            self.sittings.push(Sitting {
                first: c.id,
                who: c.who,
                from: c.when,
                to: c.when,
                changes: 1,
                runs: std::iter::once(at..at + 1).collect(),
            });
            return;
        };
        let s = &mut self.sittings[i];
        s.first = c.id;
        s.from = s.from.min(c.when);
        s.to = s.to.max(c.when);
        s.changes += 1;
        match s.runs.last_mut() {
            Some(run) if run.end == at => run.end = at + 1,
            _ => s.runs.push(at..at + 1),
        }
    }

    /// Nothing older is left to read.
    pub fn finished(&self) -> bool {
        self.next.is_empty()
    }

    /// What was read so far, newest first.
    pub fn sittings(&self) -> &[Sitting] {
        &self.sittings
    }

    /// Whether the newest `n` sittings are read to their beginning.
    pub fn complete(&self, n: usize) -> bool {
        self.finished()
            || (self.sittings.len() > n
                && self.sittings[..n]
                    .iter()
                    .all(|s| self.reached < s.from - SITTING_SECS))
    }

    /// Whether nothing was changed after a sitting: its version is the
    /// document as it is.
    pub fn is_latest(&self, sitting: usize) -> bool {
        self.sittings
            .get(sitting)
            .and_then(|s| s.runs.first())
            .is_some_and(|run| run.start == 0)
    }

    /// The document as it was when a sitting ended, everybody's changes up
    /// to then included.
    pub fn version(&self, doc: &LoroDoc, sitting: usize) -> Option<Frontiers> {
        let newest = self.sittings.get(sitting)?.runs.first()?.start;
        doc.try_vv_to_frontiers(&self.without(newest)).ok()
    }

    /// The version without the `n` newest changes.
    fn without(&self, n: usize) -> VersionVector {
        let mut vv = self.top.clone();
        for id in &self.read[..n] {
            vv.set_end(*id);
        }
        vv
    }

    /// What a sitting changed, in words, and only what it changed: what
    /// others wrote meanwhile is left out. `None`: the history could not be
    /// read.
    ///
    /// Cost: one copy of the document, then steps as long as the sitting;
    /// for a sitting somebody opened, not for a list. `doc` itself stays as
    /// it is.
    pub fn look(&self, doc: &LoroDoc, sitting: usize) -> Option<Look> {
        let s = self.sittings.get(sitting)?;
        let runs = &s.runs[..s.runs.len().min(look::MAX_RUNS)];
        let mut at = runs.first()?.start;
        let mut vv = self.without(at);
        let mut heads = doc.try_vv_to_frontiers(&vv).ok()?;
        // Newest first: where each run began and where it ended.
        let mut spans = Vec::with_capacity(runs.len());
        for run in runs {
            let to = back(doc, &heads, &mut vv, &self.read[at..run.start]).ok()?;
            heads = back(doc, &to, &mut vv, &self.read[run.clone()]).ok()?;
            at = run.end;
            spans.push((heads.clone(), to));
        }
        spans.reverse();
        let mut lines = look::between(&doc.fork(), &spans).ok()?;
        let more = lines.len().saturating_sub(look::MAX_LINES);
        lines.truncate(look::MAX_LINES);
        Some(Look {
            lines,
            more,
            whole: runs.len() == s.runs.len(),
        })
    }
}

/// A version without its newest changes (`gone`): takes them off `vv` and
/// gives its heads, `heads` being those it had. Only what those changes were
/// made on can have become a head, so this looks no further back, however
/// long the history and however many clients ever wrote.
fn back(
    doc: &LoroDoc,
    heads: &Frontiers,
    vv: &mut VersionVector,
    gone: &[ID],
) -> LoroResult<Frontiers> {
    if gone.is_empty() {
        return Ok(heads.clone());
    }
    for id in gone {
        vv.set_end(*id);
    }
    let under = gone
        .iter()
        .filter_map(|id| doc.get_change(*id))
        .flat_map(|c| c.deps.to_vec());
    let left: Frontiers = heads
        .iter()
        .chain(under)
        .filter(|id| vv.includes_id(*id))
        .collect();
    doc.try_minimize_frontiers(&left)
}

/// Whether one person may put a whole document back to an earlier version.
/// Not the ones everybody in an org writes in at once (the Drive tree, the
/// registry, tags, the inbox and calendar, an app's `studio:library`): that
/// would undo everyone's work. One of many can be (`studio:song:x`, a note,
/// a page). `doc_id`: with or without its org.
pub fn restorable(doc_id: &str) -> bool {
    let id = match doc_id.split_once('/') {
        Some((org, rest)) if !org.contains(':') => rest,
        _ => doc_id,
    };
    if id.starts_with("drive:") {
        return id.starts_with("drive:note:") || id.starts_with(crate::pages::PAGE_PREFIX);
    }
    id.split(':').count() > 2
}

/// Make the document read as it did at `version`: an edit like any other,
/// on top of all there is, not committed yet. What it replaces stays in the
/// history, and what others are writing at this moment merges in.
///
/// # Errors
///
/// A version this document does not have.
pub fn restore(doc: &LoroDoc, version: &Frontiers) -> LoroResult<()> {
    doc.revert_to(version)
}

/// The edit that takes back a [`restore`] made between `before` and
/// `after`, to be merged into the document: what was written since then, by
/// anyone, stays. It is made on a copy as of `after`, so it says nothing
/// about later edits.
///
/// # Errors
///
/// Versions this document does not have.
pub fn undo_restore(
    doc: &LoroDoc,
    before: &Frontiers,
    after: &Frontiers,
    author: &str,
) -> LoroResult<Vec<u8>> {
    let copy = doc.fork_at(after)?;
    let since = copy.oplog_vv();
    // Its own client: this edit must not reuse the document's ids.
    copy.set_peer_id(LoroDoc::new().peer_id())?;
    prepare(&copy, author);
    copy.revert_to(before)?;
    commit(&copy, author);
    Ok(copy.export(ExportMode::updates(&since))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_say_who_and_when() {
        let a = LoroDoc::new();
        prepare(&a, "cody@example.com");
        a.get_text("body").insert(0, "Amazing").unwrap();
        commit(&a, "cody@example.com");
        a.get_text("body").insert(7, " Grace").unwrap();
        commit(&a, "cody@example.com");

        // Another device edits; its changes carry its own author.
        let b = LoroDoc::new();
        prepare(&b, "Voyager");
        b.import(&a.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        b.get_text("body").insert(0, "♪ ").unwrap();
        commit(&b, "Voyager");
        a.import(&b.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();

        let h = changes(&a);
        assert!(
            h.iter().all(|c| c.when > 1_700_000_000),
            "every change has a time: {h:?}"
        );
        let who: Vec<&str> = h.iter().map(|c| c.who.as_str()).collect();
        assert!(
            who.contains(&"cody@example.com") && who.contains(&"Voyager"),
            "{who:?}"
        );
        // Cody's two quick edits are one change.
        assert_eq!(
            h.iter().filter(|c| c.who == "cody@example.com").count(),
            1,
            "{h:?}"
        );
        assert_eq!(a.get_text("body").to_string(), "♪ Amazing Grace");
    }

    /// One change by `who` at `when` (seconds after an afternoon in 2026).
    fn change(doc: &LoroDoc, who: &str, when: i64, f: impl FnOnce(&LoroDoc)) {
        f(doc);
        doc.set_next_commit_message(who);
        doc.set_next_commit_timestamp(1_790_000_000 + when);
        doc.commit();
    }

    fn sync(a: &LoroDoc, b: &LoroDoc) {
        a.import(&b.export(ExportMode::Snapshot).unwrap()).unwrap();
        b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
    }

    fn whole(doc: &LoroDoc) -> History {
        let mut h = History::of(doc);
        while !h.finished() {
            h.read(doc, 2);
        }
        h
    }

    /// `Hello [-old][+new]`, for a look at one text.
    fn text(h: &History, doc: &LoroDoc, sitting: usize) -> String {
        let look = h.look(doc, sitting).unwrap();
        assert!(look.whole);
        let [Line::Text { pieces, .. }] = look.lines.as_slice() else {
            panic!("one text: {look:?}");
        };
        pieces
            .iter()
            .map(|p| match p.mark {
                Mark::Kept => p.text.clone(),
                Mark::Added => format!("[+{}]", p.text),
                Mark::Removed => format!("[-{}]", p.text),
            })
            .collect()
    }

    const MIN: i64 = 60;

    #[test]
    fn a_pause_starts_a_new_sitting() {
        let d = LoroDoc::new();
        d.set_change_merge_interval(MERGE_SECS);
        let body = d.get_text("body");
        for (when, word) in [(0, "one "), (5 * MIN, "two "), (19 * MIN, "three ")] {
            change(&d, "mia@example.com", when, |_| {
                body.insert(body.len_unicode(), word).unwrap();
            });
        }
        change(&d, "mia@example.com", 60 * MIN, |_| {
            body.insert(body.len_unicode(), "four").unwrap();
        });
        let h = whole(&d);
        let got: Vec<_> = h
            .sittings()
            .iter()
            .map(|s| (s.changes, (s.to - s.from) / MIN))
            .collect();
        assert_eq!(got, [(1, 0), (3, 19)], "newest first");
        assert!(h.is_latest(0) && !h.is_latest(1));
        assert_eq!(text(&h, &d, 0), "one two three [+four]");
        assert_eq!(text(&h, &d, 1), "[+one two three ]");
        // Looking and asking for a version leave the document as it is.
        assert!(!d.is_detached());
        assert_eq!(body.to_string(), "one two three four");
    }

    #[test]
    fn two_people_at_once_each_have_their_own_sitting() {
        let (a, b) = (LoroDoc::new(), LoroDoc::new());
        let (ta, tb) = (a.get_text("body"), b.get_text("body"));
        change(&a, "mia@example.com", 0, |_| {
            ta.insert(0, "Milk\nBread\n").unwrap();
        });
        sync(&a, &b);
        // Two hours later, both write, in turns and offline from each other.
        let t = 120 * MIN;
        change(&a, "mia@example.com", t, |_| {
            ta.insert(ta.len_unicode(), "Eggs\n").unwrap();
        });
        change(&b, "Voyager", t + MIN, |_| {
            tb.delete(0, 5).unwrap();
            tb.insert(0, "Oat milk\n").unwrap();
        });
        sync(&a, &b);
        change(&a, "mia@example.com", t + 3 * MIN, |_| {
            ta.insert(ta.len_unicode(), "Salt\n").unwrap();
        });
        sync(&a, &b);
        assert_eq!(ta.to_string(), "Oat milk\nBread\nEggs\nSalt\n");

        for d in [&a, &b] {
            let h = whole(d);
            let mut who: Vec<_> = h
                .sittings()
                .iter()
                .map(|s| (s.who.as_str(), s.changes))
                .collect();
            who.sort_unstable();
            assert_eq!(
                who,
                [
                    ("Voyager", 1),
                    ("mia@example.com", 1),
                    ("mia@example.com", 2)
                ]
            );
            let of = |who: &str, changes: usize| {
                h.sittings()
                    .iter()
                    .position(|s| s.who == who && s.changes == changes)
                    .unwrap()
            };
            let hers = text(&h, d, of("mia@example.com", 2));
            assert!(hers.ends_with("Bread\n[+Eggs\nSalt\n]"), "{hers}");
            assert!(!hers.contains("[-"), "not what Voyager took out: {hers}");
            let its = text(&h, d, of("Voyager", 1));
            assert!(its.contains("[-Milk\n]") && its.contains("[+Oat milk\n]"));
            assert!(!its.contains("[+Eggs"), "{its}");
        }
    }

    #[test]
    fn going_back_finds_the_same_versions_as_the_whole_history_does() {
        let docs = [LoroDoc::new(), LoroDoc::new(), LoroDoc::new()];
        for (peer, d) in (1..).zip(&docs) {
            d.set_peer_id(peer).unwrap();
            d.set_change_merge_interval(0);
        }
        // Three people writing, each meeting another only now and then.
        for i in 0..60_usize {
            let (at, with) = (i % 3, (i * 7 + i / 5) % 3);
            let body = docs[at].get_text("body");
            let who = ["mia@example.com", "Voyager", "sam@example.com"][at];
            change(&docs[at], who, i as i64 * MIN, |_| {
                body.insert(0, "x").unwrap();
            });
            if at != with {
                sync(&docs[at], &docs[with]);
            }
        }
        sync(&docs[0], &docs[1]);
        sync(&docs[0], &docs[2]);
        let d = &docs[0];
        let h = whole(d);
        assert_eq!(h.read.len(), 60);
        let (mut vv, mut heads) = (h.top.clone(), d.oplog_frontiers());
        for n in 0..60 {
            heads = back(d, &heads, &mut vv, &h.read[n..=n]).unwrap();
            let same = d.try_vv_to_frontiers(&h.without(n + 1)).unwrap();
            assert_eq!(heads, same, "without the newest {}", n + 1);
        }
    }

    #[test]
    fn a_restore_is_an_edit_and_so_is_its_undo() {
        let (a, b) = (LoroDoc::new(), LoroDoc::new());
        let (ta, tb) = (a.get_text("body"), b.get_text("body"));
        change(&a, "mia@example.com", 0, |_| {
            ta.insert(0, "First draft.").unwrap();
        });
        change(&a, "mia@example.com", 60 * MIN, |_| {
            ta.delete(0, 5).unwrap();
            ta.insert(0, "Second").unwrap();
        });
        sync(&a, &b);
        let h = whole(&a);
        let first = h.version(&a, 1).unwrap();
        let before = a.state_frontiers();
        let recorded = a.oplog_vv();

        // Meanwhile, elsewhere, a line is added.
        change(&b, "Voyager", 61 * MIN, |_| {
            tb.insert(tb.len_unicode(), " And more.").unwrap();
        });
        restore(&a, &first).unwrap();
        commit(&a, "mia@example.com");
        assert_eq!(ta.to_string(), "First draft.");
        let after = a.state_frontiers();
        assert!(a.oplog_vv() > recorded, "added to, not rewritten");
        sync(&a, &b);
        assert_eq!(ta.to_string(), "First draft. And more.");

        // Undone after that: the line stays, and so does everything recorded.
        let ops = a.len_ops();
        let edit = undo_restore(&a, &before, &after, "mia@example.com").unwrap();
        a.import(&edit).unwrap();
        assert_eq!(ta.to_string(), "Second draft. And more.");
        assert!(a.len_ops() > ops);
        sync(&a, &b);
        assert_eq!(tb.to_string(), "Second draft. And more.");
        assert!(changes(&b).iter().all(|c| !c.who.is_empty()));
    }

    #[test]
    fn values_and_things_are_said_in_words() {
        let d = LoroDoc::new();
        change(&d, "mia@example.com", 0, |d| {
            d.get_text("title").insert(0, "Untitled").unwrap();
            d.get_map("settings").insert("tempo", 90).unwrap();
        });
        change(&d, "mia@example.com", 60 * MIN, |d| {
            let title = d.get_text("title");
            title.delete(0, 8).unwrap();
            title.insert(0, "Groceries").unwrap();
            d.get_map("settings").insert("tempo", 96).unwrap();
            d.get_map("settings")
                .insert("changed_at", 1_790_003_600_000i64)
                .unwrap();
            let task = d
                .get_map("tasks")
                .insert_container("t1", loro::LoroMap::new())
                .unwrap();
            task.insert("title", "Buy milk").unwrap();
            task.insert("done", false).unwrap();
        });
        change(&d, "mia@example.com", 120 * MIN, |d| {
            let Some(loro::ValueOrContainer::Container(loro::Container::Map(task))) =
                d.get_map("tasks").get("t1")
            else {
                panic!("the task");
            };
            task.insert("done", true).unwrap();
        });
        let h = whole(&d);
        let value = |of: &str, was: &str, is: &str| Line::Value {
            of: of.into(),
            was: was.into(),
            is: is.into(),
        };
        assert_eq!(
            h.look(&d, 0).unwrap().lines,
            [value("Buy milk · done", "no", "yes")]
        );
        let lines = h.look(&d, 1).unwrap().lines;
        assert!(lines.contains(&value("tempo", "90", "96")), "{lines:?}");
        assert!(
            lines.contains(&value("title", "Untitled", "Groceries")),
            "{lines:?}"
        );
        assert!(
            lines.contains(&Line::Thing {
                did: Did::Added,
                name: "Buy milk".into()
            }),
            "{lines:?}"
        );
        assert_eq!(lines.len(), 3, "the time is not said: {lines:?}");
    }

    #[test]
    fn a_long_history_is_read_from_its_end() {
        let d = LoroDoc::new();
        d.set_change_merge_interval(0);
        let body = d.get_text("body");
        for i in 0..3000 {
            let who = if i % 2 == 0 {
                "mia@example.com"
            } else {
                "Voyager"
            };
            // A sitting of ten changes, then an hour's pause.
            let when = (i / 10) * 60 * MIN + (i % 10) * MIN;
            change(&d, who, when, |_| {
                body.insert(body.len_unicode(), "x").unwrap();
            });
        }
        let mut h = History::of(&d);
        h.read(&d, 45);
        assert!(!h.finished());
        assert_eq!(h.sittings().len(), 10, "five hours, two people each");
        assert!(h.complete(8) && !h.complete(9));
        assert!(h.sittings()[..8].iter().all(|s| s.changes == 5));
        assert_eq!(h.sittings()[0].to, 1_790_000_000 + (299 * 60 + 9) * MIN);
        // As it was after the hour before last.
        let v = h.version(&d, 2).unwrap();
        assert_eq!(d.fork_at(&v).unwrap().get_text("body").len_unicode(), 2990);
    }

    #[test]
    fn what_everybody_shares_is_not_put_back_whole() {
        for id in [
            "home/drive:files",
            "drive:space",
            "home/drive:rules:journal",
            "home/studio:library",
        ] {
            assert!(!restorable(id), "{id}");
        }
        for id in ["home/drive:note:1", "drive:page:x", "home/studio:song:a/b"] {
            assert!(restorable(id), "{id}");
        }
    }
}
