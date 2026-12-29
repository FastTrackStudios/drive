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
//! An earlier Drive writes no record. What it saves over a recorded version
//! counts as having seen it (as before this module), and it takes nothing
//! from what is here.

use std::collections::{BTreeMap, HashMap};

use loro::{LoroDoc, LoroMap, LoroResult, LoroValue, TreeID, ValueOrContainer, VersionVector};
use serde::{Deserialize, Serialize};

use crate::tree::{self, Entry};

const SAVED: &str = "save:";
const KEPT: &str = "kept:";

/// Who saves, and how devices are called in the names of conflict copies.
#[derive(Clone, Copy, Debug)]
pub struct Saver<'a> {
    /// This device's id (a browser: one it keeps).
    pub device: &'a str,
    /// Names by device id ([`device_names`]).
    pub names: &'a HashMap<String, String>,
}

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

    /// The saves nobody replaced knowingly that are not `current`. None when
    /// `current` has no record: an earlier Drive saved it, over these.
    fn displaced(&self, current: &str) -> Vec<(&str, &Saved)> {
        if !self.saved.values().any(|s| s.hash == current) {
            return Vec::new();
        }
        self.saved
            .iter()
            .filter(|(device, s)| {
                let seen_by = |upto: Option<&u64>| upto.is_some_and(|n| *n >= s.nth);
                s.hash != current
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
        let device = saved.iter().find(|(_, s)| s.hash == now.hash);
        let device = device.map_or("", |(d, _)| d.as_str());
        beside.extend(put_beside(
            doc,
            &now,
            Content::of(&now),
            now.mtime,
            device,
            by.names,
        )?);
    }
    // The record about to be written over may be of a save that lost to
    // another and is not kept yet: only this device still says so. (Not when
    // the new version was made from that one.)
    beside.extend(keep(doc, &now, &m, by.names, |device, s| {
        device == by.device && base != Some(s.hash.as_str())
    })?);

    let r = Records::of(&m);
    let mut seen = r.seen_from(&now.hash);
    if let Some(mine) = r.saved.get(by.device) {
        let at = seen.entry(by.device.to_string()).or_default();
        *at = (*at).max(mine.nth);
    }
    let nth = seen.get(by.device).copied().unwrap_or_default() + 1;
    seen.insert(by.device.to_string(), nth);
    tree::set_content(doc, id, new.size, new.hash)?;
    // The first content of a file replaces nothing: it needs no record.
    if !now.hash.is_empty() {
        let saved = Saved {
            hash: new.hash.to_string(),
            size: new.size,
            at: crate::now_ms(),
            nth,
            seen,
        };
        let text = serde_json::to_string(&saved).unwrap_or_default();
        m.insert(&format!("{SAVED}{}", by.device), text)?;
    }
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

impl<'a> Content<'a> {
    fn of(e: &'a Entry) -> Content<'a> {
        Content {
            hash: &e.hash,
            size: e.size,
        }
    }
}

/// Whether file `id` has a displaced save ([`keep_displaced`] would keep
/// it).
pub fn has_displaced(doc: &LoroDoc, id: TreeID) -> bool {
    let e = tree::entry(doc, id).filter(|e| !e.dir);
    let m = tree::meta(doc, id).ok();
    e.zip(m)
        .is_some_and(|(e, m)| !Records::of(&m).displaced(&e.hash).is_empty())
}

/// Put the displaced saves of `files` beside them; the copies made. Done in
/// one place only (the node), so two devices don't both make one.
pub fn keep_displaced(
    doc: &LoroDoc,
    files: impl IntoIterator<Item = TreeID>,
    names: &HashMap<String, String>,
) -> LoroResult<Vec<TreeID>> {
    let mut out = Vec::new();
    for id in files {
        if let Some(e) = tree::entry(doc, id).filter(|e| !e.dir) {
            let m = tree::meta(doc, id)?;
            out.extend(keep(doc, &e, &m, names, |_, _| true)?);
        }
    }
    Ok(out)
}

/// The displaced saves of file `e` that are `wanted`, put beside it.
fn keep(
    doc: &LoroDoc,
    e: &Entry,
    m: &LoroMap,
    names: &HashMap<String, String>,
    wanted: impl Fn(&str, &Saved) -> bool,
) -> LoroResult<Vec<TreeID>> {
    let mut out = Vec::new();
    let records = Records::of(m);
    for (device, s) in records.displaced(&e.hash) {
        if !wanted(device, s) {
            continue;
        }
        let content = Content {
            hash: &s.hash,
            size: s.size,
        };
        out.extend(put_beside(doc, e, content, s.at, device, names)?);
        m.insert(&format!("{KEPT}{device}"), s.nth as i64)?;
    }
    Ok(out)
}

/// A version of file `e` as a file of its own beside it, named after the
/// device it is from; `None` when it is there already.
fn put_beside(
    doc: &LoroDoc,
    e: &Entry,
    version: Content<'_>,
    at: i64,
    device: &str,
    names: &HashMap<String, String>,
) -> LoroResult<Option<TreeID>> {
    let parent = tree::parent_of(doc, e.id);
    let there = tree::children(doc, parent);
    let is_copy = |x: &Entry| parse(&x.name).is_some_and(|c| c.of == e.name);
    if there.iter().any(|x| x.hash == version.hash && is_copy(x)) {
        return Ok(None);
    }
    let unnamed = if device.starts_with(BROWSER) {
        "a browser"
    } else {
        ANOTHER
    };
    let device = names.get(device).map_or(unnamed, String::as_str);
    let name = free_name(&e.name, device, &date(at), |n| {
        there.iter().any(|x| x.name == n)
    });
    let id = tree::create_file(doc, parent, &name)?;
    tree::set_content_at(doc, id, version.size, version.hash, at)?;
    Ok(Some(id))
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

/// Every file saved by a device that knows this module since version `vv` of
/// the document: those [`keep_displaced`] is to look at.
pub fn saved_since(doc: &LoroDoc, vv: &VersionVector) -> Vec<TreeID> {
    let Ok(new) = doc.export_json_updates_without_peer_compression(vv, &doc.oplog_vv()) else {
        return Vec::new();
    };
    let mut out: Vec<TreeID> = Vec::new();
    for op in new.changes.iter().flat_map(|c| &c.ops) {
        if let loro::JsonOpContent::Map(loro::JsonMapOp::Insert { key, .. }) = &op.content
            && key.starts_with(SAVED)
            && let loro::ContainerID::Normal { peer, counter, .. } = &op.container
        {
            let id = TreeID {
                peer: *peer,
                counter: *counter,
            };
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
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
        let ids = saved_since(doc, since);
        let n = keep_displaced(doc, ids, &names()).unwrap().len();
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
