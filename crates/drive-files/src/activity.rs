//! What happened to some folders of the Drive tree, and by whom, read from
//! the tree's own history: every change carries its time and its author (a
//! person, or the computer that sent the files), so nothing is kept beside
//! it. How many files a computer fetched is not here: that changes nothing
//! in the tree.

use std::collections::{HashMap, HashSet};

use loro::{
    ContainerID, ContainerType, ID, IdSpan, JsonChange, JsonMapOp, JsonOpContent, JsonTreeOp,
    LoroDoc, LoroValue, TreeID,
};

use crate::projects::{Part, Project};
use crate::{tree, working};

/// Changes by one author with a longer pause (seconds) than this between
/// them are told apart.
const PAUSE_SECS: i64 = 15 * 60;

/// A change goes on for up to a minute after the time on it.
const CHANGE_SECS: i64 = 60;

/// Of one client's changes, at most this many operations are read (a file
/// that comes is ten): enough for thousands of files, and a page that opens
/// is not held up by a whole archive that came in.
const MAX_OPS: i32 = 60_000;

/// What happened to a file. Of several things in one go, the last here
/// counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Did {
    /// To another folder, or to another name.
    Moved,
    Changed,
    Added,
    Trashed,
}

/// A file (or a folder, moved or trashed) something happened to.
#[derive(Clone, Debug, PartialEq)]
pub struct Touched {
    pub id: TreeID,
    pub name: String,
    /// A folder.
    pub dir: bool,
    pub did: Did,
}

impl Touched {
    /// A second version kept beside the file two computers changed at once
    /// (docs/working-copies.md).
    pub fn is_conflict(&self) -> bool {
        self.did == Did::Added && self.name.contains(" (conflict ")
    }
}

/// What one author did in one go.
#[derive(Clone, Debug, PartialEq)]
pub struct Activity {
    /// Who: an email, or a computer's name; empty when it was not recorded.
    pub who: String,
    /// The first and the last change, ms since the epoch.
    pub from: i64,
    pub to: i64,
    /// By name.
    pub files: Vec<Touched>,
    /// There is more of it than was read.
    pub more: bool,
}

impl Activity {
    /// How many files `did` happened to, conflicts not among them.
    pub fn count(&self, did: Did) -> usize {
        self.files
            .iter()
            .filter(|f| f.did == did && !f.dir && !f.is_conflict())
            .count()
    }

    /// How many folders `did` happened to.
    pub fn folders(&self, did: Did) -> usize {
        self.files.iter().filter(|f| f.did == did && f.dir).count()
    }

    pub fn conflicts(&self) -> usize {
        self.files.iter().filter(|f| f.is_conflict()).count()
    }
}

/// The folders of the Drive tree a project's parts are: a part in the tree
/// itself, and the synced folder behind a part on a computer that keeps a
/// working copy of it. `space`: the project's own org; parts lent by another
/// one are in its tree, not in this.
pub fn folders_of(
    registry: &LoroDoc,
    files: &LoroDoc,
    space: &str,
    project: &Project,
) -> Vec<TreeID> {
    let copies = working::working_copies(registry);
    let mut out = Vec::new();
    for part in project.parts.iter().filter(|p| p.space_in(space) == space) {
        if part.in_tree() {
            out.extend(tree::resolve(files, &part.path).flatten().map(|e| e.id));
            continue;
        }
        for copy in copies.iter().filter(|c| c.location == part.location) {
            let Some(root) = tree::parse_id(&copy.root) else {
                continue;
            };
            let synced = Part {
                path: copy.sub.clone(),
                ..Part::default()
            };
            if part.contains(&copy.sub) {
                out.push(root);
            } else if synced.contains(&part.path) {
                // The part is a folder inside the synced one.
                let path = format!(
                    "{}/{}",
                    tree::path_of(files, root),
                    synced.relative(&part.path)
                );
                out.extend(tree::resolve(files, &path).flatten().map(|e| e.id));
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// What happened in `folders` (and under them) after `since_ms`, newest
/// first. Names are today's; a file that is gone from the folder since,
/// other than into the Trash, is left out.
///
/// Cost: one look-up per client that ever wrote to the tree and one per
/// change after `since_ms`, then those changes read once.
pub fn since(files: &LoroDoc, folders: &[TreeID], since_ms: i64) -> Vec<Activity> {
    if folders.is_empty() {
        return Vec::new();
    }
    let mut changes: Vec<(JsonChange, bool)> = files
        .oplog_vv()
        .iter()
        .flat_map(|(peer, end)| {
            let (span, cut) = later(files, *peer, *end, since_ms);
            // What is missing is before the first of these.
            files
                .export_json_in_id_span(span)
                .into_iter()
                .enumerate()
                .map(move |(i, c)| (c, cut && i == 0))
        })
        .collect();
    changes.sort_by_key(|(c, _)| (c.timestamp, c.lamport));

    let mut within = Within {
        files,
        folders: folders.iter().copied().collect(),
        known: HashMap::new(),
    };
    let mut goes: Vec<Go> = Vec::new();
    let mut last: HashMap<String, usize> = HashMap::new();
    for (change, cut) in changes {
        let who = change.msg.clone().unwrap_or_default();
        let going = last
            .get(&who)
            .copied()
            .filter(|i| change.timestamp - goes[*i].to <= PAUSE_SECS);
        let at = going.unwrap_or(goes.len());
        if going.is_none() {
            goes.push(Go::new(&who, change.timestamp));
            last.insert(who, at);
        }
        let go = &mut goes[at];
        go.to = change.timestamp;
        go.more |= cut;
        for op in &change.ops {
            match done(&op.container, &op.content) {
                Some((id, Did::Trashed)) => {
                    go.trashed.insert(id);
                    go.did.entry(id).or_insert(Did::Moved);
                }
                Some((id, did)) => {
                    let known = go.did.entry(id).or_insert(did);
                    *known = did.max(*known);
                }
                None => {}
            }
        }
    }
    let mut out: Vec<Activity> = goes
        .into_iter()
        .map(|go| go.activity(&mut within))
        .filter(|a| !a.files.is_empty())
        .collect();
    out.sort_by_key(|a| std::cmp::Reverse(a.to));
    out
}

/// A client's operations after a time (its changes are in the order they
/// were made), and whether there were more than are read.
fn later(files: &LoroDoc, peer: u64, end: i32, since_ms: i64) -> (IdSpan, bool) {
    let mut start = end;
    while start > 0 {
        let Some(change) = files.get_change(ID::new(peer, start - 1)) else {
            break;
        };
        if (change.timestamp + CHANGE_SECS) * 1000 <= since_ms {
            break;
        }
        start = change.id.counter;
        if end - start > MAX_OPS {
            return (IdSpan::new(peer, end - MAX_OPS, end), true);
        }
    }
    (IdSpan::new(peer, start, end), false)
}

/// What an operation on the tree did, and to which entry.
fn done(container: &ContainerID, op: &JsonOpContent) -> Option<(TreeID, Did)> {
    match (container, op) {
        (_, JsonOpContent::Tree(JsonTreeOp::Create { target, .. })) => Some((*target, Did::Added)),
        (_, JsonOpContent::Tree(JsonTreeOp::Move { target, .. })) => Some((*target, Did::Moved)),
        // An entry's own map carries the entry's id.
        (
            ContainerID::Normal {
                peer,
                counter,
                container_type: ContainerType::Map,
            },
            JsonOpContent::Map(JsonMapOp::Insert { key, value }),
        ) => {
            let did = match key.as_str() {
                "name" => Did::Moved,
                "hash" if !matches!(value, LoroValue::String(h) if h.is_empty()) => Did::Changed,
                "trashed" => Did::Trashed,
                _ => return None,
            };
            Some((TreeID::new(*peer, *counter), did))
        }
        _ => None,
    }
}

/// One author's changes in one go, as they are read.
struct Go {
    who: String,
    from: i64,
    to: i64,
    /// The most that was done to each, the Trash aside.
    did: HashMap<TreeID, Did>,
    trashed: HashSet<TreeID>,
    more: bool,
}

impl Go {
    fn new(who: &str, at: i64) -> Go {
        Go {
            who: who.to_string(),
            from: at,
            to: at,
            did: HashMap::new(),
            trashed: HashSet::new(),
            more: false,
        }
    }

    fn activity(self, within: &mut Within) -> Activity {
        let mut files: Vec<Touched> = self
            .did
            .into_iter()
            .filter_map(|(id, did)| {
                let did = if !self.trashed.contains(&id) {
                    did
                } else if tree::in_trash(within.files, id) {
                    Did::Trashed
                } else if did > Did::Moved {
                    did
                } else {
                    // Put back since: nothing happened to it.
                    return None;
                };
                within.touched(id, did)
            })
            .collect();
        files.sort_by_cached_key(|f| (f.name.to_lowercase(), f.id));
        Activity {
            who: self.who,
            from: self.from * 1000,
            to: self.to * 1000,
            files,
            more: self.more,
        }
    }
}

/// Which entries are in the folders asked about.
struct Within<'a> {
    files: &'a LoroDoc,
    folders: HashSet<TreeID>,
    /// Folders looked at before.
    known: HashMap<TreeID, bool>,
}

impl Within<'_> {
    fn touched(&mut self, id: TreeID, did: Did) -> Option<Touched> {
        let entry = tree::entry(self.files, id)?;
        // A folder that comes, comes with its files: those are said.
        if entry.dir && matches!(did, Did::Added | Did::Changed) {
            return None;
        }
        let folder = match did {
            Did::Trashed => first_folder(self.files, id),
            _ => tree::parent_of(self.files, id),
        };
        // The folder itself, renamed or thrown away, counts too.
        let inside = self.folders.contains(&id) || folder.is_some_and(|f| self.contains(f));
        inside.then_some(Touched {
            id,
            name: entry.name,
            dir: entry.dir,
            did,
        })
    }

    fn contains(&mut self, folder: TreeID) -> bool {
        if self.folders.contains(&folder) {
            return true;
        }
        if let Some(known) = self.known.get(&folder) {
            return *known;
        }
        let inside =
            tree::parent_of(self.files, folder).is_some_and(|parent| self.contains(parent));
        self.known.insert(folder, inside);
        inside
    }
}

/// The folder an entry was made in. What is in the Trash no longer says
/// where it was; the operation that made it (its id is the entry's) does,
/// and few files are ever moved before they are thrown away.
fn first_folder(files: &LoroDoc, id: TreeID) -> Option<TreeID> {
    files
        .export_json_in_id_span(IdSpan::new(id.peer, id.counter, id.counter + 1))
        .iter()
        .flat_map(|c| &c.ops)
        .find_map(|op| match &op.content {
            JsonOpContent::Tree(JsonTreeOp::Create { target, parent, .. }) if *target == id => {
                *parent
            }
            _ => None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::projects::{self, TREE};

    const T0: i64 = 1_790_000_000;

    /// One change by `who`, `at` seconds in.
    fn change<R>(doc: &LoroDoc, who: &str, at: i64, f: impl FnOnce(&LoroDoc) -> R) -> R {
        let r = f(doc);
        doc.set_next_commit_message(who);
        doc.set_next_commit_timestamp(T0 + at);
        doc.commit();
        r
    }

    fn file(d: &LoroDoc, folder: TreeID, name: &str) -> TreeID {
        let id = tree::create_file(d, Some(folder), name).unwrap();
        tree::set_content(d, id, 4, &"a".repeat(64)).unwrap();
        id
    }

    fn said(a: &Activity) -> Vec<(&str, Did)> {
        a.files.iter().map(|f| (f.name.as_str(), f.did)).collect()
    }

    #[test]
    fn what_happened_since_by_whom() {
        let d = LoroDoc::new();
        d.set_change_merge_interval(0);
        let (song, other, kick, old) = change(&d, "Voyager", 0, |d| {
            let song = tree::mkdir(d, None, "Paper Boats").unwrap();
            let stems = tree::mkdir(d, Some(song), "Stems").unwrap();
            let other = tree::mkdir(d, None, "Another Song").unwrap();
            let kick = file(d, stems, "kick.wav");
            let old = file(d, song, "old mix.wav");
            (song, other, kick, old)
        });
        let (h, m) = (3600, 60);
        change(&d, "Voyager", 10 * h, |d| {
            tree::set_content(d, kick, 9, &"b".repeat(64)).unwrap();
            file(d, song, "snare.wav");
            file(d, other, "not here.wav");
        });
        change(&d, "Studio PC", 10 * h + 5 * m, |d| {
            file(d, song, "kick (conflict Studio PC 2026-09-21).wav");
        });
        change(&d, "Voyager", 10 * h + 10 * m, |d| {
            tree::trash(d, old).unwrap();
        });
        change(&d, "mia@example.com", 12 * h, |d| {
            let e = tree::lookup(d, Some(song), "snare.wav").unwrap();
            tree::rename(d, e.id, Some(song), "Snare Top.wav").unwrap();
        });

        let got = since(&d, &[song], (T0 + h) * 1000);
        let who: Vec<&str> = got.iter().map(|a| a.who.as_str()).collect();
        assert_eq!(who, ["mia@example.com", "Voyager", "Studio PC"]);
        assert_eq!(said(&got[0]), [("Snare Top.wav", Did::Moved)]);
        assert_eq!(
            said(&got[1]),
            [
                ("kick.wav", Did::Changed),
                ("old mix.wav", Did::Trashed),
                ("Snare Top.wav", Did::Added),
            ],
            "one go, the other song's file not in it"
        );
        assert_eq!(got[1].from, (T0 + 10 * h) * 1000);
        assert_eq!(got[1].to, (T0 + 10 * h + 10 * m) * 1000);
        assert_eq!((got[2].conflicts(), got[2].count(Did::Added)), (1, 0));

        assert!(since(&d, &[song], (T0 + 13 * h) * 1000).is_empty());
        assert!(since(&d, &[], 0).is_empty());
        // All there is: the first go, too.
        assert_eq!(since(&d, &[song], 0).len(), 4);
    }

    #[test]
    fn what_came_back_from_the_trash_is_not_missing() {
        let d = LoroDoc::new();
        d.set_change_merge_interval(0);
        let (song, stems, mix) = change(&d, "Voyager", 0, |d| {
            let song = tree::mkdir(d, None, "Paper Boats").unwrap();
            let stems = tree::mkdir(d, Some(song), "Stems").unwrap();
            (song, stems, file(d, song, "mix.wav"))
        });
        let h = 3600;
        change(&d, "Voyager", h, |d| {
            tree::trash(d, mix).unwrap();
            tree::trash(d, stems).unwrap();
        });
        let got = since(&d, &[song], T0 * 1000 + 600_000);
        assert_eq!(
            said(&got[0]),
            [("mix.wav", Did::Trashed), ("Stems", Did::Trashed)]
        );
        let trashed = |a: &Activity| (a.count(Did::Trashed), a.folders(Did::Trashed));
        assert_eq!(trashed(&got[0]), (1, 1), "a folder is not a file");

        change(&d, "mia@example.com", 2 * h, |d| {
            tree::rename(d, mix, Some(song), "mix.wav").unwrap();
            // Thrown away and put back at once: it is new all the same.
            let bass = file(d, song, "bass.wav");
            tree::trash(d, bass).unwrap();
            tree::rename(d, bass, Some(song), "bass.wav").unwrap();
        });
        let got = since(&d, &[song], T0 * 1000 + 600_000);
        assert_eq!(
            said(&got[0]),
            [("bass.wav", Did::Added), ("mix.wav", Did::Moved)]
        );
        assert_eq!(said(&got[1]), [("Stems", Did::Trashed)]);
    }

    #[test]
    fn a_projects_folders_are_its_parts_in_the_tree_and_their_working_copies() {
        let files = LoroDoc::new();
        let songs = tree::mkdir(&files, None, "Songs").unwrap();
        let boats = tree::mkdir(&files, Some(songs), "Paper Boats").unwrap();
        let mixes = tree::mkdir(&files, None, "Mixes").unwrap();
        let reg = LoroDoc::new();
        working::bind(
            &reg,
            &working::WorkingCopy {
                root: tree::id_string(songs),
                device: "pc".into(),
                location: "music".into(),
                sub: "Work/Songs".into(),
                added: 1,
            },
        )
        .unwrap();
        let folders = |parts: &[(&str, &str)]| {
            let reg = reg.fork();
            let p = projects::add_project(&reg, "Paper Boats", "Project").unwrap();
            for (location, path) in parts {
                projects::add_part(&reg, &p, "part", location, path).unwrap();
            }
            folders_of(&reg, &files, "home", &projects::projects(&reg)[0])
        };
        assert_eq!(folders(&[(TREE, "Mixes")]), [mixes]);
        // The synced folder is inside the part, or the part inside it.
        assert_eq!(folders(&[("music", "Work")]), [songs]);
        assert_eq!(folders(&[("music", "Work/Songs/Paper Boats")]), [boats]);
        assert!(folders(&[("music", "Photos"), ("other", "Work")]).is_empty());
        assert!(folders(&[(TREE, "Gone")]).is_empty());
    }
}
