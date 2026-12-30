//! Two saves of one file that did not know of each other: made on two
//! computers while apart, or over a version that arrived while the file was
//! open. The tree has one content per file, so one of them takes the name
//! and the other is kept beside it, as `name (conflict DEVICE DATE).ext`.
//!
//! A file's `hash`, `size` and `mtime` in the tree are its current version:
//! of two concurrent writes the document keeps one and drops the other
//! without a word. So a device that *replaces* a version also writes a
//! record of its own beside them ([`Saved`], one per device and file, in the
//! file's metadata under `save:<device>`): what it saved, and which saves of
//! the others it had seen. A save that no other had seen, and that is not
//! the current version, was displaced: nobody chose to replace it. The node,
//! where everybody's changes meet, puts it back beside the file
//! ([`keep_displaced`]) and notes that it did (`kept:<device>`).
//!
//! A copy says what it is of (`beside`: the file and the version), so when
//! two nodes put the same save back, one of the two goes ([`twice`]).
//!
//! An earlier Drive writes no record. For what it saved, the document's own
//! history says whether it knew of the other version ([`History`]).
//!
//! A record is one *writer's*: of two processes of one computer that both
//! wrote the same one, apart, one record would be gone with its save. So
//! anything but the agent itself (a command, a browser's tab) adds its own
//! document's id to the device's ([`writer`]).

use std::collections::{BTreeMap, HashMap, HashSet};

use loro::{
    ContainerID, ID, JsonMapOp, JsonOpContent, LoroDoc, LoroMap, LoroResult, LoroValue, TreeID,
    ValueOrContainer, VersionVector,
};
use serde::{Deserialize, Serialize};

use crate::tree::{self, Entry};

const SAVED: &str = "save:";
const KEPT: &str = "kept:";
const BESIDE: &str = "beside";

/// Who saves, and how devices are called in the names of conflict copies.
#[derive(Clone, Copy, Debug)]
pub struct Saver<'a> {
    /// This device's id (a browser: one it keeps), or this [`writer`]'s.
    pub device: &'a str,
    /// Names by device id ([`device_names`]).
    pub names: &'a HashMap<String, String>,
}

/// The id a process saves under that is not the only one of `device`: its
/// document is another one than the agent's, and so is its record.
pub fn writer(device: &str, doc: &LoroDoc) -> String {
    format!("{device}{WRITER}{:x}", doc.peer_id())
}

const WRITER: char = '+';

/// Every device's name, by id.
pub fn device_names(space: &LoroDoc) -> HashMap<String, String> {
    crate::space::devices(space)
        .into_iter()
        .map(|d| (d.id, d.name))
        .collect()
}

/// A file's new content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Content<'a> {
    pub hash: &'a str,
    pub size: u64,
}

/// One device's latest save of a file, as recorded in the tree.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Saved {
    #[serde(rename = "h")]
    hash: String,
    #[serde(rename = "s")]
    size: u64,
    /// When (ms, by that device's clock).
    #[serde(rename = "t")]
    at: i64,
    /// How many times this device replaced this file.
    #[serde(rename = "n")]
    nth: u64,
    /// The saves it was made from or over: up to which of each device's.
    #[serde(rename = "seen")]
    seen: BTreeMap<String, u64>,
    /// The version it was made from; empty when not known.
    #[serde(rename = "p", default, skip_serializing_if = "String::is_empty")]
    made_from: String,
    /// The first operation of the change it is in: `counter@peer`.
    #[serde(rename = "o", default, skip_serializing_if = "String::is_empty")]
    op: String,
}

impl Saved {
    fn is_in(&self, past: &VersionVector) -> bool {
        // (A record without it is of a Drive in between: as if it was seen.)
        ID::try_from(self.op.as_str()).map_or(true, |id| past.includes_id(id))
    }
}

/// The records on one file.
#[derive(Debug, Default)]
struct Records {
    saved: BTreeMap<String, Saved>,
    /// Each device's saves that were put beside the file already.
    kept: BTreeMap<String, u64>,
}

impl Records {
    fn of(m: &LoroMap) -> Records {
        let mut r = Records::default();
        m.for_each(|key, v| {
            let ValueOrContainer::Value(v) = v else {
                return;
            };
            if let Some(device) = key.strip_prefix(SAVED) {
                if let LoroValue::String(s) = v
                    && let Ok(saved) = serde_json::from_str(&s)
                {
                    r.saved.insert(device.to_string(), saved);
                }
            } else if let Some(device) = key.strip_prefix(KEPT)
                && let LoroValue::I64(n) = v
            {
                r.kept.insert(device.to_string(), n.max(0) as u64);
            }
        });
        r
    }

    /// The saves nobody replaced knowingly that are not `current`. When
    /// `current` has no record an earlier Drive saved it: over those that
    /// are in its `past` (over all, when that is not known).
    fn displaced(&self, current: &str, past: Option<&VersionVector>) -> Vec<(&str, &Saved)> {
        let recorded = self.saved.values().any(|s| s.hash == current);
        self.saved
            .iter()
            .filter(|(device, s)| {
                let seen_by = |upto: Option<&u64>| upto.is_some_and(|n| *n >= s.nth);
                s.hash != current
                    && (recorded || past.is_some_and(|p| !s.is_in(p)))
                    && !seen_by(self.kept.get(*device))
                    && !self
                        .saved
                        .iter()
                        .any(|(d, other)| d != *device && seen_by(other.seen.get(*device)))
            })
            .map(|(d, s)| (d.as_str(), s))
            .collect()
    }

    /// What a save over `current` has seen: that version's own history, or
    /// all there is when no record says who wrote it.
    fn seen_from(&self, current: &str) -> BTreeMap<String, u64> {
        let known = self.saved.values().any(|s| s.hash == current);
        let mut out = self.kept.clone();
        for s in self.saved.values() {
            if !known || s.hash == current {
                for (d, n) in &s.seen {
                    let at = out.entry(d.clone()).or_default();
                    *at = (*at).max(*n);
                }
            }
        }
        out
    }
}

/// A file's new content, saved by `by`, who had the version `base` before it
/// (its hash; `None`: not known, it is meant to replace whatever is there).
/// When another version is there by now, that one is kept beside the file:
/// the program that saves goes on with the name it has open. Returns the
/// copies made. For a page, or for the same content, nothing is written.
pub fn save(
    doc: &LoroDoc,
    id: TreeID,
    new: Content<'_>,
    base: Option<&str>,
    by: Saver<'_>,
) -> LoroResult<Vec<TreeID>> {
    let Some(now) = tree::entry(doc, id).filter(|e| e.hash != new.hash && e.page.is_empty()) else {
        return Ok(Vec::new());
    };
    let m = tree::meta(doc, id)?;
    let mut beside = Vec::new();
    if !now.hash.is_empty() && base.is_some_and(|b| b != now.hash) {
        let saved = Records::of(&m).saved;
        let whose = saved.iter().find(|(_, s)| s.hash == now.hash);
        let version = Version {
            content: Content::of(&now),
            at: now.mtime,
            device: whose.map_or("", |(d, _)| d.as_str()),
            made_from: whose.map_or("", |(_, s)| s.made_from.as_str()),
        };
        beside.extend(put_beside(doc, &now, version, by.names)?);
    }
    // The record about to be written over may be of a save that lost to
    // another and is not kept yet: only this device still says so. (Not when
    // the new version was made from that one.)
    beside.extend(keep(doc, &now, &m, None, by.names, |device, s| {
        device == by.device && base != Some(s.hash.as_str())
    })?);

    let r = Records::of(&m);
    let mut seen = r.seen_from(&now.hash);
    if let Some(mine) = r.saved.get(by.device) {
        let at = seen.entry(by.device.to_string()).or_default();
        *at = (*at).max(mine.nth);
        // What that one had seen was replaced then: it still is.
        for (d, n) in &mine.seen {
            let at = seen.entry(d.clone()).or_default();
            *at = (*at).max(*n);
        }
    }
    let nth = seen.get(by.device).copied().unwrap_or_default() + 1;
    seen.insert(by.device.to_string(), nth);
    let op = next_op(doc);
    tree::set_content(doc, id, new.size, new.hash)?;
    // (Also of a file's first content: an empty entry may be filled on two
    // computers.)
    let saved = Saved {
        hash: new.hash.to_string(),
        size: new.size,
        at: crate::now_ms(),
        nth,
        seen,
        made_from: base.unwrap_or_default().to_string(),
        op,
    };
    let text = serde_json::to_string(&saved).unwrap_or_default();
    m.insert(&format!("{SAVED}{}", by.device), text)?;
    Ok(beside)
}

/// File `from` takes the place of file `onto`, as a program saves that
/// writes a new file and renames it over the old one. `onto` stays the file
/// it was, with its tags and links, and gets the new content (over the
/// version `base`, as in [`save`]); the entry `from` goes to the Trash with
/// the content that was replaced. Returns the copies [`save`] made.
pub fn replace(
    doc: &LoroDoc,
    onto: TreeID,
    from: TreeID,
    base: Option<&str>,
    by: Saver<'_>,
) -> LoroResult<Vec<TreeID>> {
    let (Some(old), Some(new)) = (tree::entry(doc, onto), tree::entry(doc, from)) else {
        return Ok(Vec::new());
    };
    let beside = if new.hash.is_empty() {
        Vec::new()
    } else {
        save(doc, onto, Content::of(&new), base, by)?
    };
    if !old.hash.is_empty() {
        tree::set_content_at(doc, from, old.size, &old.hash, old.mtime)?;
    }
    tree::rename(doc, from, tree::parent_of(doc, onto), &old.name)?;
    tree::trash(doc, from)?;
    Ok(beside)
}

/// The version of file `id` that is about to be replaced, in the Trash as a
/// file of its own (once), so it can be found. Nothing when the file is at
/// another version than `hash`.
pub fn keep_in_trash(doc: &LoroDoc, id: TreeID, hash: &str) -> LoroResult<()> {
    let Some(e) = tree::entry(doc, id).filter(|e| e.hash == hash && !hash.is_empty()) else {
        return Ok(());
    };
    let bin = tree::lookup(doc, None, tree::TRASH).filter(|e| e.dir);
    if bin.is_some_and(|bin| {
        let there = tree::children(doc, Some(bin.id));
        there.iter().any(|x| x.hash == hash)
    }) {
        return Ok(());
    }
    let copy = tree::create_file(doc, tree::parent_of(doc, id), &e.name)?;
    tree::set_content_at(doc, copy, e.size, hash, e.mtime)?;
    tree::trash(doc, copy)?;
    Ok(())
}

impl<'a> Content<'a> {
    fn of(e: &'a Entry) -> Content<'a> {
        Content {
            hash: &e.hash,
            size: e.size,
        }
    }
}

/// The first operation of the change `doc` is making now.
fn next_op(doc: &LoroDoc) -> String {
    let peer = doc.peer_id();
    let next = doc.oplog_vv().get(&peer).copied().unwrap_or(0);
    ID::new(peer, next).to_string()
}

/// Whether file `id` has a displaced save ([`keep_displaced`] would keep
/// it).
pub fn has_displaced(doc: &LoroDoc, id: TreeID, history: &History) -> bool {
    let e = tree::entry(doc, id).filter(|e| !e.dir);
    let m = tree::meta(doc, id).ok();
    e.zip(m).is_some_and(|(e, m)| {
        let records = Records::of(&m);
        !records
            .displaced(&e.hash, history.past_of(id, &e.hash))
            .is_empty()
            || !history.displaced(id, &e, &records).is_empty()
    })
}

/// The versions of file `id` that [`keep_displaced`] would keep and that can
/// wait: the file's records alone say they were displaced, so they still do
/// later.
pub fn can_wait(doc: &LoroDoc, id: TreeID) -> Vec<String> {
    let e = tree::entry(doc, id).filter(|e| !e.dir);
    let m = tree::meta(doc, id).ok();
    e.zip(m).map_or_else(Vec::new, |(e, m)| {
        let records = Records::of(&m);
        let lost = records.displaced(&e.hash, None);
        lost.into_iter().map(|(_, s)| s.hash.clone()).collect()
    })
}

/// Put the displaced saves of `files` beside them, but those of `not_yet`
/// (by hash); the copies made. Done in one place only (the node), so two
/// devices don't both make one.
pub fn keep_displaced(
    doc: &LoroDoc,
    files: impl IntoIterator<Item = TreeID>,
    history: &History,
    names: &HashMap<String, String>,
    not_yet: &HashSet<String>,
) -> LoroResult<Vec<TreeID>> {
    let mut out = Vec::new();
    for id in files {
        if let Some(e) = tree::entry(doc, id).filter(|e| !e.dir) {
            let m = tree::meta(doc, id)?;
            let past = history.past_of(id, &e.hash);
            out.extend(keep(doc, &e, &m, past, names, |_, s| {
                !not_yet.contains(&s.hash)
            })?);
            for w in history.displaced(id, &e, &Records::of(&m)) {
                let version = Version {
                    content: Content {
                        hash: &w.hash,
                        size: w.size,
                    },
                    at: w.at,
                    device: "",
                    made_from: "",
                };
                out.extend(put_beside(doc, &e, version, names)?);
            }
        }
    }
    Ok(out)
}

/// The displaced saves of file `e` that are `wanted`, put beside it.
fn keep(
    doc: &LoroDoc,
    e: &Entry,
    m: &LoroMap,
    past: Option<&VersionVector>,
    names: &HashMap<String, String>,
    wanted: impl Fn(&str, &Saved) -> bool,
) -> LoroResult<Vec<TreeID>> {
    let mut out = Vec::new();
    let records = Records::of(m);
    for (device, s) in records.displaced(&e.hash, past) {
        if !wanted(device, s) {
            continue;
        }
        let version = Version {
            content: Content {
                hash: &s.hash,
                size: s.size,
            },
            at: s.at,
            device,
            made_from: &s.made_from,
        };
        out.extend(put_beside(doc, e, version, names)?);
        m.insert(&format!("{KEPT}{device}"), s.nth as i64)?;
    }
    Ok(out)
}

/// A version of a file, to be kept beside it.
struct Version<'a> {
    content: Content<'a>,
    at: i64,
    /// Whose it is; empty when nobody says.
    device: &'a str,
    /// The version it was made from; empty when not known.
    made_from: &'a str,
}

/// A version of file `e` as a file of its own beside it, named after the
/// device it is from; `None` when it is there already. A copy that holds
/// the version this one was made from gets this one: a program that saves
/// every minute makes one copy, not one a minute.
fn put_beside(
    doc: &LoroDoc,
    e: &Entry,
    v: Version<'_>,
    names: &HashMap<String, String>,
) -> LoroResult<Option<TreeID>> {
    let parent = tree::parent_of(doc, e.id);
    let there = tree::children(doc, parent);
    let copies = || {
        there
            .iter()
            .filter(|x| parse(&x.name).is_some_and(|c| c.of == e.name))
    };
    let Content { hash, size } = v.content;
    if copies().any(|x| x.hash == hash) {
        return Ok(None);
    }
    if !v.made_from.is_empty()
        && let Some(x) = copies().find(|x| x.hash == v.made_from)
    {
        tree::set_content_at(doc, x.id, size, hash, v.at)?;
        mark(doc, x.id, e.id, hash)?;
        return Ok(Some(x.id));
    }
    let id = v.device.split(WRITER).next().unwrap_or_default();
    let unnamed = if id.starts_with(BROWSER) {
        "a browser"
    } else {
        ANOTHER
    };
    let device = names.get(id).map_or(unnamed, String::as_str);
    let name = free_name(&e.name, device, &date(v.at), |n| {
        there.iter().any(|x| x.name == n)
    });
    let id = tree::create_file(doc, parent, &name)?;
    tree::set_content_at(doc, id, size, hash, v.at)?;
    mark(doc, id, e.id, hash)?;
    Ok(Some(id))
}

/// Say that `copy` holds the version `hash` of file `of`.
fn mark(doc: &LoroDoc, copy: TreeID, of: TreeID, hash: &str) -> LoroResult<()> {
    let m = tree::meta(doc, copy)?;
    m.insert(BESIDE, format!("{} {hash}", tree::id_string(of)))
}

/// What a copy is of, while it is as it was made: in its folder, with its
/// name and its content.
#[derive(PartialEq, Eq, Hash)]
struct Beside {
    parent: Option<TreeID>,
    mark: String,
    name: String,
}

fn untouched(doc: &LoroDoc, id: TreeID) -> Option<Beside> {
    let e = tree::entry(doc, id).filter(|e| !e.dir && !e.hash.is_empty())?;
    let mark = match tree::meta(doc, id).ok()?.get(BESIDE)? {
        ValueOrContainer::Value(LoroValue::String(s)) => s.to_string(),
        _ => return None,
    };
    let hash = mark.split_once(' ').map(|(_, hash)| hash);
    if hash != Some(e.hash.as_str()) || tree::in_trash(doc, id) {
        return None;
    }
    Some(Beside {
        parent: tree::parent_of(doc, id),
        mark,
        name: parse(&e.name)?.of,
    })
}

/// The copies that are there twice, of those beside any of `among`: two
/// nodes put the same save back before they heard of each other. The same
/// one of the two everywhere, so that one stays.
pub fn twice(doc: &LoroDoc, among: impl IntoIterator<Item = TreeID>) -> Vec<TreeID> {
    let mut out = Vec::new();
    let mut looked_at = HashSet::new();
    for id in among {
        let Some(of) = untouched(doc, id) else {
            continue;
        };
        let there = tree::children(doc, of.parent);
        let same = there
            .iter()
            .map(|x| x.id)
            .filter(|x| untouched(doc, *x).as_ref() == Some(&of));
        let mut same: Vec<TreeID> = same.collect();
        same.sort_by_key(|x| (x.peer, x.counter));
        if looked_at.insert(of) {
            out.extend(same.into_iter().skip(1));
        }
    }
    out
}

/// Content given to a file, as the document's history has it.
#[derive(Clone, Debug)]
struct Write {
    id: ID,
    /// What its writer had.
    past: VersionVector,
    hash: String,
    size: u64,
    at: i64,
}

impl Write {
    /// Whether whoever made this one had `other`.
    fn knew(&self, other: &Write) -> bool {
        (self.id.peer == other.id.peer && self.id.counter > other.id.counter)
            || self.past.includes_id(other.id)
    }
}

/// What files were given for content since a version of the document.
#[derive(Clone, Debug, Default)]
pub struct History(HashMap<TreeID, Vec<Write>>);

impl History {
    /// Since version `vv`.
    pub fn since(doc: &LoroDoc, vv: &VersionVector) -> History {
        let mut out = History::default();
        let Ok(new) = doc.export_json_updates_without_peer_compression(vv, &doc.oplog_vv()) else {
            return out;
        };
        for c in &new.changes {
            let mut past = None;
            // The size is written before the hash, the time after it.
            let mut sizes: HashMap<TreeID, u64> = HashMap::new();
            for op in &c.ops {
                let (
                    JsonOpContent::Map(JsonMapOp::Insert { key, value }),
                    ContainerID::Normal { peer, counter, .. },
                ) = (&op.content, &op.container)
                else {
                    continue;
                };
                let file = TreeID::new(*peer, *counter);
                match (key.as_str(), value) {
                    ("size", LoroValue::I64(n)) => {
                        sizes.insert(file, (*n).max(0) as u64);
                    }
                    ("hash", LoroValue::String(hash)) if !hash.is_empty() => {
                        let past = past
                            .get_or_insert_with(|| {
                                let deps = c.deps.as_slice().into();
                                doc.frontiers_to_vv(&deps).unwrap_or_default()
                            })
                            .clone();
                        out.0.entry(file).or_default().push(Write {
                            id: ID::new(c.id.peer, op.counter),
                            past,
                            hash: hash.to_string(),
                            size: sizes.get(&file).copied().unwrap_or_default(),
                            at: 0,
                        });
                    }
                    ("mtime", LoroValue::I64(at)) => {
                        if let Some(w) = out.0.get_mut(&file).and_then(|w| w.last_mut())
                            && w.id.peer == c.id.peer
                            && w.at == 0
                        {
                            w.at = *at;
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    /// The files.
    pub fn files(&self) -> Vec<TreeID> {
        self.0.keys().copied().collect()
    }

    /// What the writer of `current` had, if it was written since.
    fn past_of(&self, file: TreeID, current: &str) -> Option<&VersionVector> {
        let writes = self.0.get(&file)?;
        writes
            .iter()
            .rev()
            .find(|w| w.hash == current)
            .map(|w| &w.past)
    }

    /// The versions of file `e` that no later writer had, where an earlier
    /// Drive (which writes no record) made one of the two.
    fn displaced(&self, file: TreeID, e: &Entry, records: &Records) -> Vec<&Write> {
        let recorded = |hash: &str| records.saved.values().any(|s| s.hash == hash);
        let writes = self.0.get(&file).map_or(&[][..], Vec::as_slice);
        // (Not in the time between: no writer had it, and it is not there.)
        if e.hash.is_empty() || !e.page.is_empty() {
            return Vec::new();
        }
        let both = recorded(&e.hash);
        let lost = writes.iter().filter(|w| {
            w.hash != e.hash
                && !(both && recorded(&w.hash))
                && !writes.iter().any(|other| other.knew(w))
        });
        let mut out: Vec<&Write> = Vec::new();
        for w in lost {
            if !out.iter().any(|x| x.hash == w.hash) {
                out.push(w);
            }
        }
        out
    }
}

/// In a name, for a device that is not known.
const ANOTHER: &str = "another computer";

/// What the ids of browsers start with (the registry does not list them).
pub const BROWSER: &str = "browser-";

/// Every file that has a record of a save.
pub fn all_saved(doc: &LoroDoc) -> Vec<TreeID> {
    let has_record = |id: TreeID| {
        tree::meta(doc, id).is_ok_and(|m| {
            let mut has = false;
            m.for_each(|key, _| has |= key.starts_with(SAVED));
            has
        })
    };
    let files = tree::files(doc).into_iter().map(|(_, e)| e.id);
    files.filter(|id| has_record(*id)).collect()
}

/// The device whose save a file's current version is; `None` where no record
/// says so (its first version, or one an earlier Drive saved).
pub fn saved_by(doc: &LoroDoc, id: TreeID) -> Option<String> {
    let now = tree::entry(doc, id)?;
    let saved = Records::of(&tree::meta(doc, id).ok()?).saved;
    let mut by = saved.into_iter().filter(|(_, s)| s.hash == now.hash);
    by.next().map(|(device, _)| device)
}

// ── Names ───────────────────────────────────────────────────────────────

/// A conflict copy's name, taken apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Copy {
    /// The file it is a version of (its name in the same folder).
    pub of: String,
    /// The device whose version it is, by name.
    pub device: String,
    /// `YYYY-MM-DD`, and a number from the second of that day on.
    pub date: String,
}

/// `dir/name.ext` → `dir/name (conflict DEVICE DATE).ext`. `rel` may be a
/// path; a device's name cannot make it another one.
pub fn copy_name(rel: &str, device: &str, date: &str) -> String {
    let (dir, name) = match rel.rsplit_once('/') {
        Some((d, n)) => (Some(d), n),
        None => (None, rel),
    };
    let device: String = device
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | '\0' | '(' | ')') {
                '-'
            } else {
                c
            }
        })
        .collect();
    let tag = format!(" (conflict {device} {date})");
    let named = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem}{tag}.{ext}"),
        _ => format!("{name}{tag}"),
    };
    match dir {
        Some(d) => format!("{d}/{named}"),
        None => named,
    }
}

/// The first of [`copy_name`]'s names that is not `taken`.
pub fn free_name(rel: &str, device: &str, date: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut name = copy_name(rel, device, date);
    let mut n = 2;
    while taken(&name) {
        name = copy_name(rel, device, &format!("{date} {n}"));
        n += 1;
    }
    name
}

/// What a file's name says it is a conflict copy of; `None` for any other
/// name.
pub fn parse(name: &str) -> Option<Copy> {
    const TAG: &str = " (conflict ";
    let at = name.rfind(TAG)?;
    let (inner, ext) = name[at + TAG.len()..].split_once(')')?;
    if !(ext.is_empty() || ext.starts_with('.')) {
        return None;
    }
    let is_date = |s: &str| {
        s.len() == 10
            && s.bytes().enumerate().all(|(i, b)| match i {
                4 | 7 => b == b'-',
                _ => b.is_ascii_digit(),
            })
    };
    let (rest, last) = inner.rsplit_once(' ')?;
    let (device, date) = if is_date(last) {
        (rest, last.to_string())
    } else {
        // A second one of that day: `DEVICE DATE N`.
        let (device, day) = rest.rsplit_once(' ')?;
        let numbered = is_date(day) && !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit());
        numbered.then(|| (device, format!("{day} {last}")))?
    };
    Some(Copy {
        of: format!("{}{ext}", &name[..at]),
        device: device.to_string(),
        date,
    })
}

/// `YYYY-MM-DD` (UTC) of a time in ms.
pub fn date(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{m:02}-{d:02}", if m <= 2 { y + 1 } else { y })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(c: char) -> String {
        c.to_string().repeat(64)
    }

    fn names() -> HashMap<String, String> {
        [("a", "Studio PC"), ("b", "Laptop")]
            .map(|(id, n)| (id.to_string(), n.to_string()))
            .into()
    }

    fn fork(doc: &LoroDoc) -> LoroDoc {
        let d = LoroDoc::new();
        d.import(&doc.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        d
    }

    fn meet(a: &LoroDoc, b: &LoroDoc) {
        for (from, to) in [(a, b), (b, a)] {
            from.commit();
            let new = from
                .export(loro::ExportMode::updates(&to.oplog_vv()))
                .unwrap();
            to.import(&new).unwrap();
        }
    }

    /// `hash` saved in `doc` by `device`, from the version `base`.
    fn put(doc: &LoroDoc, id: TreeID, device: &str, hash: char, base: Option<char>) -> usize {
        let names = names();
        let (hash, base) = (h(hash), base.map(h));
        let new = Content {
            hash: &hash,
            size: hash.len() as u64,
        };
        let by = Saver {
            device,
            names: &names,
        };
        let n = save(doc, id, new, base.as_deref(), by).unwrap().len();
        doc.commit();
        n
    }

    /// Two copies of a tree with one file (version `0`).
    fn apart() -> (LoroDoc, LoroDoc, TreeID) {
        let a = LoroDoc::new();
        let id = tree::create_file(&a, None, "mix.rpp").unwrap();
        tree::set_content(&a, id, 3, &h('0')).unwrap();
        a.commit();
        let b = fork(&a);
        (a, b, id)
    }

    /// Every version there is, by the name it has.
    fn versions(doc: &LoroDoc) -> Vec<(String, char)> {
        let list = tree::children(doc, None);
        let one = |e: Entry| (e.name, e.hash.chars().next().unwrap_or(' '));
        list.into_iter().map(one).collect()
    }

    fn displaced(doc: &LoroDoc, since: &VersionVector) -> usize {
        let history = History::since(doc, since);
        let ids = history.files();
        let n = keep_displaced(doc, ids, &history, &names(), &HashSet::new())
            .unwrap()
            .len();
        doc.commit();
        n
    }

    #[test]
    fn two_saves_made_apart_are_both_kept() {
        let (a, b, id) = apart();
        let since = a.oplog_vv();
        assert_eq!(put(&a, id, "a", '1', Some('0')), 0);
        // The laptop saved several times: its last version is the one.
        put(&b, id, "b", '2', Some('0'));
        put(&b, id, "b", '3', Some('2'));
        meet(&a, &b);

        assert_eq!(displaced(&a, &since), 1);
        let have: Vec<char> = versions(&a).into_iter().map(|(_, v)| v).collect();
        assert_eq!(have.len(), 2);
        assert!(have.contains(&'1') && have.contains(&'3'), "{have:?}");
        let copy = versions(&a)
            .into_iter()
            .find_map(|(n, v)| parse(&n).map(|c| (c, v)))
            .unwrap();
        assert_eq!(copy.0.of, "mix.rpp");
        let whose = if copy.1 == '1' { "Studio PC" } else { "Laptop" };
        assert_eq!(copy.0.device, whose);

        // Once, however often it is looked at, here or after a restart.
        assert_eq!(displaced(&a, &since), 0);
        meet(&a, &b);
        assert_eq!(displaced(&b, &since), 0);
        // And later saves are ordinary ones.
        let now = tree::entry(&b, id).unwrap().hash.chars().next();
        let since = b.oplog_vv();
        put(&b, id, "b", '4', now);
        put(&a, id, "a", '4', None);
        meet(&a, &b);
        assert_eq!(displaced(&a, &since), 0, "the same bytes twice");
        assert_eq!(versions(&a).len(), 2);
    }

    #[test]
    fn a_save_that_saw_the_other_replaces_it() {
        let (a, b, id) = apart();
        let since = a.oplog_vv();
        put(&a, id, "a", '1', Some('0'));
        meet(&a, &b);
        put(&b, id, "b", '2', Some('1'));
        meet(&a, &b);
        put(&a, id, "a", '0', Some('2'));
        meet(&a, &b);
        assert_eq!(displaced(&a, &since), 0);
        assert_eq!(versions(&a), [("mix.rpp".to_string(), '0')]);
    }

    #[test]
    fn a_version_that_arrived_while_the_file_was_open_is_kept_beside_it() {
        let (a, b, id) = apart();
        put(&b, id, "b", '2', Some('0'));
        meet(&a, &b);
        let since = a.oplog_vv();
        // Opened at version 0, saved now, and then again.
        assert_eq!(put(&a, id, "a", '1', Some('0')), 1);
        assert_eq!(put(&a, id, "a", '3', Some('1')), 0);
        meet(&a, &b);
        assert_eq!(displaced(&b, &since), 0);
        let v = versions(&b);
        assert!(v.contains(&("mix.rpp".to_string(), '3')), "{v:?}");
        let copy = v.iter().find(|(_, v)| *v == '2').unwrap();
        assert_eq!(parse(&copy.0).unwrap().device, "Laptop");
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn a_save_that_lost_is_kept_even_when_that_device_saves_again_first() {
        // Whichever of the two wins, its loser saves again before the node
        // looked: no version goes.
        let (a, b, id) = apart();
        let since = a.oplog_vv();
        put(&a, id, "a", '1', Some('0'));
        put(&b, id, "b", '2', Some('0'));
        meet(&a, &b);
        let won = tree::entry(&a, id).unwrap().hash.chars().next().unwrap();
        let (doc, loser) = if won == '1' { (&b, "b") } else { (&a, "a") };
        assert_eq!(put(doc, id, loser, '5', Some(won)), 1);
        meet(&a, &b);
        displaced(&a, &since);
        let have: Vec<char> = versions(&a).into_iter().map(|(_, v)| v).collect();
        let lost = if won == '1' { '2' } else { '1' };
        assert!(have.contains(&'5') && have.contains(&lost), "{have:?}");
        assert_eq!(have.len(), 2, "the winner was replaced knowingly");
    }

    #[test]
    fn a_save_of_an_earlier_drive_makes_no_copies() {
        let (a, b, id) = apart();
        let since = a.oplog_vv();
        put(&a, id, "a", '1', Some('0'));
        meet(&a, &b);
        tree::set_content(&b, id, 9, &h('2')).unwrap();
        meet(&a, &b);
        assert_eq!(displaced(&a, &since), 0);
        // And the next save by this one starts from it.
        put(&a, id, "a", '3', Some('2'));
        assert_eq!(displaced(&a, &since), 0);
        assert_eq!(versions(&a), [("mix.rpp".to_string(), '3')]);
    }

    #[test]
    fn a_save_made_apart_from_an_earlier_drives_is_kept_whichever_wins() {
        // Two updated computers and one that is not, all apart.
        let (a, b, id) = apart();
        let c = fork(&a);
        let since = a.oplog_vv();
        put(&a, id, "a", '1', Some('0'));
        put(&b, id, "b", '2', Some('0'));
        tree::set_content(&c, id, 9, &h('3')).unwrap();
        meet(&a, &b);
        meet(&a, &c);
        assert_eq!(displaced(&a, &since), 2);
        let mut have: Vec<char> = versions(&a).into_iter().map(|(_, v)| v).collect();
        have.sort_unstable();
        assert_eq!(have, ['1', '2', '3']);
        let of = |v| versions(&a).into_iter().find(|(_, x)| *x == v).unwrap().0;
        for (v, name) in [('1', "Studio PC"), ('2', "Laptop")] {
            if let Some(c) = parse(&of(v)) {
                assert_eq!(c.device, name);
            }
        }
        let since = a.oplog_vv();
        assert_eq!(displaced(&a, &since), 0);

        // And one the node had looked at already when the other came.
        let (a, c, id) = apart();
        put(&a, id, "a", '1', Some('0'));
        a.commit();
        let looked_at = a.oplog_vv();
        tree::set_content(&c, id, 8, &h('4')).unwrap();
        tree::set_content(&c, id, 9, &h('3')).unwrap();
        meet(&a, &c);
        if tree::entry(&a, id).unwrap().hash == h('3') {
            assert_eq!(displaced(&a, &looked_at), 1);
            assert!(versions(&a).iter().any(|(_, v)| *v == '1'));
        }
    }

    #[test]
    fn two_processes_of_one_computer_are_two_writers() {
        // The mount and a command, each with a document of its own.
        let (a, b, id) = apart();
        let since = a.oplog_vv();
        put(&a, id, "a", '1', Some('0'));
        put(&b, id, &writer("a", &b), '2', Some('0'));
        meet(&a, &b);
        assert_eq!(displaced(&a, &since), 1);
        let copies = versions(&a);
        let copy = copies.iter().find_map(|(n, _)| parse(n)).unwrap();
        assert_eq!(copy.device, "Studio PC");
        assert_eq!(copies.len(), 2);
    }

    #[test]
    fn an_empty_file_filled_on_two_computers_keeps_both_texts() {
        let a = LoroDoc::new();
        let id = tree::create_file(&a, None, "notes.txt").unwrap();
        a.commit();
        let b = fork(&a);
        let since = a.oplog_vv();
        put(&a, id, "a", '1', Some(' '));
        put(&b, id, "b", '2', None);
        meet(&a, &b);
        assert_eq!(displaced(&a, &since), 1);
        assert_eq!(versions(&a).len(), 2);
    }

    #[test]
    fn saving_every_minute_on_both_sides_makes_one_copy_of_each() {
        let (a, b, id) = apart();
        put(&a, id, "a", '1', Some('0'));
        meet(&a, &b);
        put(&b, id, "b", '2', Some('0'));
        meet(&a, &b);
        // Neither reads the file again: each goes on from what it saved.
        for (n, (ours, theirs)) in [('3', '4'), ('5', '6'), ('7', '8')].into_iter().enumerate() {
            let last = |first: char| char::from_u32(first as u32 + 2 * n as u32 - 2);
            let base = if n == 0 { Some('1') } else { last('3') };
            put(&a, id, "a", ours, base);
            meet(&a, &b);
            let base = if n == 0 { Some('2') } else { last('4') };
            put(&b, id, "b", theirs, base);
            meet(&a, &b);
        }
        let all = versions(&a);
        assert_eq!(all.len(), 3, "{all:?}");
        assert!(all.contains(&("mix.rpp".to_string(), '8')));
        assert!(all.iter().any(|(_, v)| *v == '7'), "{all:?}");
    }

    #[test]
    fn a_version_replaced_on_purpose_stays_replaced_after_a_conflict() {
        let (a, b, id) = apart();
        let c = fork(&a);
        let since = a.oplog_vv();
        put(&a, id, "a", '1', Some('0'));
        meet(&a, &b);
        put(&b, id, "b", '2', Some('1'));
        put(&c, id, "c", '3', Some('0'));
        meet(&b, &c);
        displaced(&b, &since);
        let now = tree::entry(&b, id).unwrap().hash.chars().next();
        put(&b, id, "b", '5', now);
        let looked_at = b.oplog_vv();
        put(&b, id, "b", '6', Some('5'));
        displaced(&b, &looked_at);
        assert!(!versions(&b).iter().any(|(_, v)| *v == '1'));
    }

    #[test]
    fn the_size_is_always_the_one_of_the_version_that_won() {
        for (first, second) in [(5u64, 9u64), (9, 5)] {
            let (a, b, id) = apart();
            tree::set_content(&a, id, 5, &h('0')).unwrap();
            meet(&a, &b);
            tree::set_content(&a, id, first, &h('1')).unwrap();
            tree::set_content(&b, id, second, &h('2')).unwrap();
            meet(&a, &b);
            let e = tree::entry(&a, id).unwrap();
            let size = if e.hash == h('1') { first } else { second };
            assert_eq!(e.size, size);
        }
    }

    #[test]
    fn names_go_together_and_come_apart() {
        let n = copy_name("Song/mix.v2.rpp", "Studio PC", "2026-12-29");
        assert_eq!(n, "Song/mix.v2 (conflict Studio PC 2026-12-29).rpp");
        let c = parse("mix.v2 (conflict Studio PC 2026-12-29).rpp").unwrap();
        assert_eq!(
            (c.of.as_str(), c.device.as_str(), c.date.as_str()),
            ("mix.v2.rpp", "Studio PC", "2026-12-29")
        );
        assert_eq!(copy_name("README", "L", "d"), "README (conflict L d)");
        assert_eq!(copy_name(".hidden", "L", "d"), ".hidden (conflict L d)");
        let c = parse("notes (conflict Laptop 2026-12-29 3)").unwrap();
        assert_eq!((c.of.as_str(), c.date.as_str()), ("notes", "2026-12-29 3"));
        // A device whose name could end the tag or start a folder.
        let odd = copy_name("a.txt", "PC (old) 1/2", "2026-12-29");
        assert_eq!(parse(&odd).unwrap().of, "a.txt");
        assert!(!odd.contains('/'));
        for other in [
            "mix.rpp",
            "mix (2).rpp",
            "a (conflict of interest).txt",
            "a (conflict Laptop 2026-12-29) more.txt",
            "a (conflict Laptop yesterday).txt",
        ] {
            assert_eq!(parse(other), None, "{other}");
        }
        assert_eq!(date(1_798_502_400_000), "2026-12-29");
    }

    #[test]
    fn a_file_renamed_over_another_leaves_it_the_same_file() {
        let doc = LoroDoc::new();
        let names = names();
        let by = Saver {
            device: "a",
            names: &names,
        };
        let song = tree::mkdir(&doc, None, "Song").unwrap();
        let mix = tree::create_file(&doc, Some(song), "mix.rpp").unwrap();
        tree::set_content(&doc, mix, 3, &h('1')).unwrap();
        let tmp = tree::create_file(&doc, Some(song), ".mix.rpp.tmp").unwrap();
        tree::set_content(&doc, tmp, 4, &h('2')).unwrap();
        let beside = replace(&doc, mix, tmp, Some(&h('1')), by).unwrap();
        assert!(beside.is_empty());
        let now = tree::entry(&doc, mix).unwrap();
        assert_eq!((now.size, now.hash), (4, h('2')));
        assert_eq!(tree::path_of(&doc, mix), "Song/mix.rpp");
        // The version it replaced is in the Trash, under its own name.
        let gone = tree::entry(&doc, tmp).unwrap();
        assert_eq!((gone.size, gone.hash), (3, h('1')));
        assert_eq!(tree::path_of(&doc, tmp), "Trash/mix.rpp");

        // A version from elsewhere that the program had not read is in the
        // folder too, not only in the Trash.
        tree::set_content(&doc, mix, 5, &h('3')).unwrap();
        let tmp = tree::create_file(&doc, Some(song), ".mix.rpp.tmp").unwrap();
        tree::set_content(&doc, tmp, 6, &h('4')).unwrap();
        let beside = replace(&doc, mix, tmp, Some(&h('2')), by).unwrap();
        assert_eq!(beside.len(), 1);
        assert_eq!(tree::entry(&doc, beside[0]).unwrap().hash, h('3'));
        assert_eq!(tree::entry(&doc, mix).unwrap().hash, h('4'));
    }
}
