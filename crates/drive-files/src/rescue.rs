//! Work done in a folder while another computer threw that folder away.
//!
//! Two devices that are apart: one puts a folder in the Trash, the other
//! saves a new take in it (or moves files there). Merged, the take is in the Trash with its folder,
//! and on the device that made it the file leaves its place. Whoever threw
//! the folder away never saw the take, so nobody chose that. So the Trash
//! notes at which point in the document's history an entry went into it and
//! from where ([`note`]); what was made or saved without knowing of that
//! point is found again ([`unknown_to_the_trash`]) and put back where it was
//! ([`put_back`]), in a folder of the same name. The rest stays in the Trash.
//!
//! The node does it, where everybody's changes meet: once, not on each
//! device.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use loro::{
    ContainerID, ID, JsonMapOp, JsonOpContent, JsonTreeOp, LoroDoc, LoroResult, LoroValue, PeerID,
    TreeID, VersionVector,
};
use serde::{Deserialize, Serialize};

use crate::tree;

/// The key of the note on an entry in the Trash.
const WENT: &str = "went";

/// How an entry went into the Trash.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Went {
    /// The first change that is part of it: `counter@peer`.
    at: String,
    /// The folder it was in; empty for the top.
    from: String,
    /// Its name there.
    name: String,
}

/// Note on `id`, about to go into the Trash, from where and when.
pub(crate) fn note(doc: &LoroDoc, id: TreeID, name: &str) -> LoroResult<()> {
    let peer = doc.peer_id();
    let next = doc.oplog_vv().get(&peer).copied().unwrap_or(0);
    let went = Went {
        at: ID::new(peer, next).to_string(),
        from: tree::parent_of(doc, id).map_or(String::new(), tree::id_string),
        name: name.to_string(),
    };
    let text = serde_json::to_string(&went).unwrap_or_default();
    tree::meta(doc, id)?.insert(WENT, text)
}

fn went(doc: &LoroDoc, id: TreeID) -> Option<Went> {
    let v = tree::meta(doc, id).ok()?.get(WENT)?;
    let LoroValue::String(s) = v.into_value().ok()? else {
        return None;
    };
    serde_json::from_str(&s).ok()
}

/// The entry of the Trash `id` is, or is in.
fn top_in_trash(doc: &LoroDoc, id: TreeID) -> Option<TreeID> {
    let mut at = id;
    loop {
        let up = tree::parent_of(doc, at)?;
        let is_bin = tree::parent_of(doc, up).is_none()
            && tree::entry(doc, up).is_some_and(|e| e.dir && e.name == tree::TRASH);
        if is_bin {
            return Some(at);
        }
        at = up;
    }
}

/// What changes did to an entry.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Did {
    /// Gave it content.
    wrote: bool,
    /// Put it in another folder.
    moved: bool,
    /// Put it in the Trash.
    threw_away: bool,
}

/// One change to the document: who made it, knowing what, and what it did.
struct Change {
    peer: PeerID,
    knew: VersionVector,
    did: BTreeMap<TreeID, Did>,
}

/// What the changes to `doc` since version `from` did, in the order the
/// document has them.
fn changes_since(doc: &LoroDoc, from: &VersionVector) -> Vec<Change> {
    let Ok(new) = doc.export_json_updates_without_peer_compression(from, &doc.oplog_vv()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for c in &new.changes {
        let mut did: BTreeMap<TreeID, Did> = BTreeMap::new();
        for op in &c.ops {
            match (&op.content, &op.container) {
                (
                    JsonOpContent::Map(JsonMapOp::Insert { key, value }),
                    ContainerID::Normal { peer, counter, .. },
                ) if matches!(key.as_str(), "hash" | "page" | WENT)
                    && !matches!(value, LoroValue::String(s) if s.is_empty()) =>
                {
                    let to = did.entry(TreeID::new(*peer, *counter)).or_default();
                    if key == WENT {
                        to.threw_away = true;
                    } else {
                        to.wrote = true;
                    }
                }
                (JsonOpContent::Tree(JsonTreeOp::Move { target, .. }), _) => {
                    did.entry(*target).or_default().moved = true;
                }
                _ => {}
            }
        }
        if !did.is_empty() {
            let deps = c.deps.as_slice().into();
            out.push(Change {
                peer: c.id.peer,
                knew: doc.frontiers_to_vv(&deps).unwrap_or_default(),
                did,
            });
        }
    }
    out
}

/// What is in the Trash of what changed since version `from` of the
/// document, and was made, saved or put there by somebody who did not know
/// that it (or the folder it is in) had been thrown away.
pub fn unknown_to_the_trash(doc: &LoroDoc, from: &VersionVector) -> Vec<TreeID> {
    let touched: BTreeSet<TreeID> = changes_since(doc, from)
        .into_iter()
        .flat_map(|c| c.did.into_keys())
        .collect();
    let tops: BTreeSet<TreeID> = touched
        .into_iter()
        .filter_map(|id| top_in_trash(doc, id))
        .collect();
    unknown_in(doc, tops)
}

/// [`unknown_to_the_trash`] since the beginning.
pub fn all_unknown_to_the_trash(doc: &LoroDoc) -> Vec<TreeID> {
    let bins = tree::children(doc, None)
        .into_iter()
        .filter(|e| tree::in_trash(doc, e.id));
    let tops = bins.flat_map(|bin| tree::children(doc, Some(bin.id)));
    unknown_in(doc, tops.map(|e| e.id))
}

fn unknown_in(doc: &LoroDoc, tops: impl IntoIterator<Item = TreeID>) -> Vec<TreeID> {
    // What one device threw away is looked at together, from the first of
    // it on and without its own changes, which knew: a thousand files
    // thrown away at once are one look at the history, not a thousand.
    let mut by_who: BTreeMap<PeerID, Vec<(TreeID, ID)>> = BTreeMap::new();
    for top in tops {
        if let Some(at) = went(doc, top).and_then(|w| ID::try_from(w.at.as_str()).ok()) {
            by_who.entry(at.peer).or_default().push((top, at));
        }
    }
    let mut out = Vec::new();
    for (who, tops) in by_who {
        let first = tops.iter().map(|(_, at)| *at).min_by_key(|at| at.counter);
        let Some(mut then) = first.and_then(|at| doc.frontiers_to_vv(&at.into())) else {
            continue;
        };
        if let Some(all) = doc.oplog_vv().get(&who) {
            then.insert(who, *all);
        }
        let tops: BTreeMap<TreeID, ID> = tops.into_iter().collect();
        let mut found: BTreeMap<TreeID, Did> = BTreeMap::new();
        for c in changes_since(doc, &then) {
            let knew = |at: &ID| c.peer == at.peer || c.knew.includes_id(*at);
            // Whoever made this change threw it away too: with what they had
            // put in it before.
            let too: BTreeSet<TreeID> = c
                .did
                .iter()
                .filter(|(id, did)| did.threw_away && tops.get(id).is_some_and(|at| !knew(at)))
                .map(|(id, _)| *id)
                .collect();
            if !too.is_empty() {
                found.retain(|id, _| !top_in_trash(doc, *id).is_some_and(|t| too.contains(&t)));
            }
            for (id, did) in &c.did {
                let top = top_in_trash(doc, *id).filter(|t| !too.contains(t));
                if top.and_then(|t| tops.get(&t)).is_none_or(knew) {
                    continue;
                }
                let all = found.entry(*id).or_default();
                all.wrote |= did.wrote;
                all.moved |= did.moved;
            }
        }
        // (That it was moved elsewhere at the same time is not work to save:
        // one of the two wins, and it was thrown away.)
        out.extend(
            found
                .into_iter()
                .filter(|(id, did)| did.wrote || (did.moved && !tops.contains_key(id)))
                .map(|(id, _)| id),
        );
    }
    out
}

/// The folder to put something new in that was meant for `parent`: that
/// one, or, when somebody threw it (or a folder around it) away meanwhile,
/// one of its name where it was. What a person puts in a folder is never
/// found in the Trash afterwards.
pub fn home_for(doc: &LoroDoc, parent: Option<TreeID>) -> LoroResult<Option<TreeID>> {
    place(doc, parent, &mut HashSet::new())
}

/// Put `ids` back where they were before they, or the folders they are in,
/// went into the Trash. Folders that are not there any more are made again;
/// a name that is taken gets a number. The paths they are at now.
pub fn put_back(doc: &LoroDoc, ids: &[TreeID]) -> LoroResult<Vec<String>> {
    // Folders before what is in them, which comes along.
    let mut ids = ids.to_vec();
    ids.sort_by_key(|id| tree::path_of(doc, *id).split('/').count());
    let mut out = Vec::new();
    for id in &ids {
        let Some(e) = tree::entry(doc, *id).filter(|_| top_in_trash(doc, *id).is_some()) else {
            continue;
        };
        let (parent, name) = match went(doc, *id).filter(|_| top_in_trash(doc, *id) == Some(*id)) {
            Some(w) => (tree::parse_id(&w.from), w.name),
            None => (tree::parent_of(doc, *id), e.name),
        };
        let folder = place(doc, parent, &mut HashSet::new())?;
        let taken: HashSet<String> = tree::children(doc, folder)
            .into_iter()
            .map(|e| e.name)
            .collect();
        tree::rename(
            doc,
            *id,
            folder,
            &tree::unused_name(&name, |n| taken.contains(n)),
        )?;
        out.push(tree::path_of(doc, *id));
    }
    Ok(out)
}

/// The folder to use for folder `id`: itself when it is not in the Trash,
/// else one of its name where it was.
fn place(
    doc: &LoroDoc,
    id: Option<TreeID>,
    passed: &mut HashSet<TreeID>,
) -> LoroResult<Option<TreeID>> {
    let Some(id) = id else {
        return Ok(None);
    };
    // (A folder whose old place was itself inside it: the top will do.)
    if !passed.insert(id) {
        return Ok(None);
    }
    let Some(e) = tree::entry(doc, id) else {
        return Ok(None);
    };
    if !tree::in_trash(doc, id) {
        return Ok(Some(id));
    }
    let (parent, name) = if top_in_trash(doc, id) == Some(id) {
        match went(doc, id) {
            Some(w) => (tree::parse_id(&w.from), w.name),
            None => (None, e.name),
        }
    } else if top_in_trash(doc, id).is_none() {
        // The Trash itself: where an entry with no note came from.
        return Ok(None);
    } else {
        (tree::parent_of(doc, id), e.name)
    };
    let parent = place(doc, parent, passed)?;
    let there = tree::children(doc, parent);
    if let Some(d) = there.iter().find(|e| e.dir && e.name == name) {
        return Ok(Some(d.id));
    }
    let free = tree::unused_name(&name, |n| there.iter().any(|e| e.name == n));
    tree::mkdir(doc, parent, &free).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use loro::ExportMode;

    /// `a` as another device has it.
    fn other(a: &LoroDoc) -> LoroDoc {
        let b = LoroDoc::new();
        b.import(&a.export(ExportMode::Snapshot).unwrap()).unwrap();
        b
    }

    fn meet(a: &LoroDoc, b: &LoroDoc) {
        a.commit();
        b.commit();
        let (to_b, to_a) = (
            a.export(ExportMode::updates(&b.oplog_vv())).unwrap(),
            b.export(ExportMode::updates(&a.oplog_vv())).unwrap(),
        );
        a.import(&to_a).unwrap();
        b.import(&to_b).unwrap();
    }

    fn file(doc: &LoroDoc, parent: Option<TreeID>, name: &str, hash: &str) -> TreeID {
        let id = tree::create_file(doc, parent, name).unwrap();
        tree::set_content(doc, id, 1, hash).unwrap();
        id
    }

    fn paths(doc: &LoroDoc) -> Vec<String> {
        let mut p: Vec<String> = tree::files(doc).into_iter().map(|(p, _)| p).collect();
        p.sort();
        p
    }

    /// Studio/Song A/Audio/one.wav, on two devices.
    fn two() -> (LoroDoc, LoroDoc, TreeID, TreeID) {
        let a = LoroDoc::new();
        let studio = tree::mkdir(&a, None, "Studio").unwrap();
        let song = tree::mkdir(&a, Some(studio), "Song A").unwrap();
        let audio = tree::mkdir(&a, Some(song), "Audio").unwrap();
        file(&a, Some(audio), "one.wav", "h1");
        a.commit();
        let b = other(&a);
        (a, b, song, audio)
    }

    #[test]
    fn a_take_made_in_a_folder_thrown_away_elsewhere_comes_back_alone() {
        for trash_arrives_first in [true, false] {
            let (a, b, song, audio) = two();
            tree::trash(&a, song).unwrap();
            file(&b, Some(audio), "two.wav", "h2");
            // The node hears one first, then the other.
            let node = other(if trash_arrives_first { &a } else { &b });
            let (first, second) = if trash_arrives_first {
                (&a, &b)
            } else {
                (&b, &a)
            };
            meet(&node, first);
            assert!(all_unknown_to_the_trash(&node).is_empty());
            let seen = node.oplog_vv();
            meet(&node, second);

            let lost = unknown_to_the_trash(&node, &seen);
            assert_eq!(lost.len(), 1, "trash first: {trash_arrives_first}");
            assert_eq!(all_unknown_to_the_trash(&node), lost);
            let at = put_back(&node, &lost).unwrap();
            assert_eq!(at, ["Studio/Song A/Audio/two.wav"]);
            node.commit();
            assert_eq!(
                paths(&node),
                ["Studio/Song A/Audio/two.wav", "Trash/Song A/Audio/one.wav"]
            );
            // It is not looked for twice.
            assert!(unknown_to_the_trash(&node, &VersionVector::default()).is_empty());
        }
    }

    #[test]
    fn what_was_thrown_away_with_others_is_looked_after_as_well() {
        let (a, b, song, audio) = two();
        let other_song = tree::mkdir(&a, None, "Song B").unwrap();
        tree::trash_all(&a, &[other_song, song]).unwrap();
        file(&b, Some(audio), "two.wav", "h2");
        meet(&a, &b);
        let lost = all_unknown_to_the_trash(&a);
        assert_eq!(
            put_back(&a, &lost).unwrap(),
            ["Studio/Song A/Audio/two.wav"]
        );
    }

    #[test]
    fn a_file_saved_while_it_was_thrown_away_elsewhere_comes_back() {
        let (a, b, song, _) = two();
        let one = tree::resolve(&a, "Studio/Song A/Audio/one.wav")
            .flatten()
            .unwrap()
            .id;
        tree::trash(&a, one).unwrap();
        tree::set_content(&b, one, 2, "h1 edited").unwrap();
        // Another file took the name meanwhile.
        meet(&a, &b);
        let audio = tree::lookup(&a, Some(song), "Audio").unwrap().id;
        file(&a, Some(audio), "one.wav", "h3");
        a.commit();
        let lost = unknown_to_the_trash(&a, &VersionVector::default());
        assert_eq!(lost, [one]);
        put_back(&a, &lost).unwrap();
        assert_eq!(
            paths(&a),
            [
                "Studio/Song A/Audio/one (2).wav",
                "Studio/Song A/Audio/one.wav"
            ]
        );
        assert_eq!(tree::entry(&a, one).unwrap().hash, "h1 edited");
    }

    #[test]
    fn what_was_thrown_away_knowingly_stays_there() {
        let (a, b, song, audio) = two();
        // Made just before, by the same person.
        file(&a, Some(audio), "two.wav", "h2");
        tree::trash(&a, song).unwrap();
        a.commit();
        // A folder made elsewhere meanwhile holds nothing.
        tree::mkdir(&b, Some(audio), "Empty").unwrap();
        // Somebody who sees it in the Trash works on it there.
        meet(&a, &b);
        file(&b, Some(audio), "three.wav", "h3");
        meet(&a, &b);
        assert!(unknown_to_the_trash(&a, &VersionVector::default()).is_empty());
        assert!(unknown_to_the_trash(&b, &VersionVector::default()).is_empty());
    }

    #[test]
    fn files_moved_into_a_folder_thrown_away_elsewhere_come_back() {
        let (a, b, song, audio) = two();
        let stems = tree::mkdir(&b, None, "Stems").unwrap();
        file(&b, Some(stems), "kick.wav", "h4");
        let loose = file(&b, None, "loose.wav", "h5");
        meet(&a, &b);
        tree::trash(&a, song).unwrap();
        tree::rename(&b, stems, Some(audio), "Stems").unwrap();
        tree::rename(&b, loose, Some(song), "loose.wav").unwrap();
        // That one is renamed there too is nothing to save.
        tree::rename(&b, song, None, "Song B").unwrap();
        meet(&a, &b);
        if tree::in_trash(&a, song) {
            let lost = unknown_to_the_trash(&a, &VersionVector::default());
            assert_eq!(lost.len(), 2);
            let mut at = put_back(&a, &lost).unwrap();
            at.sort();
            assert_eq!(at, ["Studio/Song A/Audio/Stems", "Studio/Song A/loose.wav"]);
        }
        let live = |p: &String| !p.starts_with("Trash/");
        assert_eq!(
            paths(&a).iter().filter(|p| live(p)).count(),
            if tree::in_trash(&a, song) { 2 } else { 3 }
        );
    }

    #[test]
    fn a_folder_thrown_away_twice_over_is_made_again_up_to_the_top() {
        let (a, b, song, audio) = two();
        // The inner folder first, then the one it had been in.
        tree::trash(&a, audio).unwrap();
        tree::trash(&a, song).unwrap();
        file(&b, Some(audio), "two.wav", "h2");
        meet(&a, &b);
        let lost = unknown_to_the_trash(&a, &VersionVector::default());
        let at = put_back(&a, &lost).unwrap();
        assert_eq!(at, ["Studio/Song A/Audio/two.wav"]);
    }

    #[test]
    fn what_two_people_both_threw_away_stays_there() {
        for saved_before in [false, true] {
            let (a, b, song, audio) = two();
            if saved_before {
                file(&b, Some(audio), "two.wav", "h2");
            }
            tree::trash(&a, song).unwrap();
            tree::trash(&b, song).unwrap();
            meet(&a, &b);
            assert!(all_unknown_to_the_trash(&a).is_empty(), "{saved_before}");
            assert!(all_unknown_to_the_trash(&b).is_empty());
        }
    }

    #[test]
    fn many_files_thrown_away_at_once_are_one_look() {
        let a = LoroDoc::new();
        let mut all = Vec::new();
        for folder in 0..60 {
            let folder = tree::mkdir(&a, None, &format!("Take {folder}")).unwrap();
            all.extend((0..50).map(|n| file(&a, Some(folder), &format!("{n}.wav"), "h")));
        }
        a.commit();
        let b = other(&a);
        // As `tree::trash` does, less its look for a free name.
        tree::trash(&a, all[0]).unwrap();
        let bin = tree::parent_of(&a, all[0]);
        for (n, id) in all.iter().enumerate().skip(1) {
            note(&a, *id, &format!("{n}.wav")).unwrap();
            a.get_tree("files").mov(*id, bin).unwrap();
        }
        tree::set_content(&b, all[7], 2, "edited").unwrap();
        meet(&a, &b);
        let start = std::time::Instant::now();
        assert_eq!(all_unknown_to_the_trash(&a), [all[7]]);
        // (A look for each took minutes.)
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }

    #[test]
    fn something_new_for_a_folder_in_the_trash_goes_where_it_was() {
        let (a, _, song, audio) = two();
        assert_eq!(home_for(&a, Some(audio)).unwrap(), Some(audio));
        assert_eq!(home_for(&a, None).unwrap(), None);
        tree::trash(&a, song).unwrap();
        let there = home_for(&a, Some(audio)).unwrap().unwrap();
        assert_eq!(tree::path_of(&a, there), "Studio/Song A/Audio");
        assert_eq!(home_for(&a, Some(audio)).unwrap(), Some(there));
    }
}
