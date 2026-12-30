//! How much a location's `.drive-trash` holds, as its own computer last
//! counted it: what rules and working copies removed stays there until a
//! person empties it, so it has to be seen. Kept beside the location in the
//! space's registry (`trash_files`, `trash_bytes`, `trash_oldest`).

use loro::LoroDoc;

use crate::space::{self, Location};

/// What is in a trash.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Trash {
    pub files: i64,
    pub bytes: i64,
    /// About when the first of it came in (ms since the epoch; 0: nothing
    /// in it).
    pub oldest: i64,
}

impl Trash {
    /// Count one file in.
    pub fn add(&mut self, bytes: i64, since: i64) {
        self.oldest = if self.files == 0 {
            since
        } else {
            self.oldest.min(since)
        };
        self.files += 1;
        self.bytes += bytes;
    }
}

/// Record what a location's trash holds. Writes nothing when it is what is
/// known already, and nothing for a location no longer in the registry.
/// Says whether it wrote.
pub fn set(doc: &LoroDoc, location: &str, now: Trash) -> loro::LoroResult<bool> {
    if of(doc, location).unwrap_or_default() == now {
        return Ok(false);
    }
    let Some(m) = space::location_map(doc, location) else {
        return Ok(false);
    };
    m.insert("trash_files", now.files)?;
    m.insert("trash_bytes", now.bytes)?;
    m.insert("trash_oldest", now.oldest)?;
    Ok(true)
}

/// What a location's trash holds; `None` when its computer never said (an
/// agent from before it counted) or the location is not known.
pub fn of(doc: &LoroDoc, location: &str) -> Option<Trash> {
    let m = space::location_map(doc, location)?;
    m.get("trash_files")?;
    Some(Trash {
        files: space::n(&m, "trash_files"),
        bytes: space::n(&m, "trash_bytes"),
        oldest: space::n(&m, "trash_oldest"),
    })
}

/// The disk a location's path is on, of those its computer has told of.
pub fn disk(doc: &LoroDoc, location: &Location) -> Option<space::Volume> {
    space::volumes(doc)
        .into_iter()
        .filter(|v| v.device == location.device && v.total > 0 && on(&location.path, &v.mount))
        .max_by_key(|v| v.mount.len())
}

/// Whether a trash is worth emptying: it holds more than a quarter of what
/// is free on its disk.
pub fn too_big(doc: &LoroDoc, location: &Location, trash: Trash) -> bool {
    disk(doc, location).is_some_and(|v| trash.bytes > v.free / 4)
}

/// The bytes in those trashes of a computer that are worth emptying
/// ([`too_big`]); 0 when none is.
pub fn to_empty(doc: &LoroDoc, device: &str) -> i64 {
    space::locations(doc)
        .iter()
        .filter(|l| l.device == device)
        .filter_map(|l| of(doc, &l.id).filter(|t| t.files > 0 && too_big(doc, l, *t)))
        .map(|t| t.bytes)
        .sum()
}

/// Whether `path` is `mount` or under it.
fn on(path: &str, mount: &str) -> bool {
    let mount = mount.trim_end_matches('/');
    path.strip_prefix(mount)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::space::Volume;

    fn location(path: &str) -> Location {
        Location {
            id: "l".into(),
            name: "Samples".into(),
            device: "d".into(),
            path: path.into(),
            volume: String::new(),
            storage: String::new(),
            mirror_of: String::new(),
            index: String::new(),
            files: 0,
            bytes: 0,
            built: 0,
        }
    }

    fn disk(mount: &str, free: i64) -> Volume {
        Volume {
            device: "d".into(),
            name: mount.into(),
            mount: mount.into(),
            fs: "ext4".into(),
            total: 1000,
            free,
            removable: false,
            seen: 0,
        }
    }

    #[test]
    fn the_same_count_is_written_once() {
        let doc = LoroDoc::new();
        let mut held = Trash::default();
        held.add(40, 9);
        held.add(2, 5);
        assert_eq!(
            held,
            Trash {
                files: 2,
                bytes: 42,
                oldest: 5
            }
        );
        assert!(!set(&doc, "l", held).expect("no location, no write"));
        assert_eq!(of(&doc, "l"), None);

        space::add_location(&doc, &location("/mnt/media/Samples")).expect("added");
        assert_eq!(of(&doc, "l"), None, "its computer has not counted yet");
        assert!(set(&doc, "l", held).expect("written"));
        assert_eq!(of(&doc, "l"), Some(held));
        doc.commit();
        let before = doc.state_frontiers();
        assert!(!set(&doc, "l", held).expect("unchanged"));
        doc.commit();
        assert_eq!(doc.state_frontiers(), before, "nothing was written");
        assert!(set(&doc, "l", Trash::default()).expect("emptied"));
        assert_eq!(of(&doc, "l"), Some(Trash::default()));
    }

    #[test]
    fn it_is_too_big_beside_what_is_free_on_its_own_disk() {
        let doc = LoroDoc::new();
        let disks = [disk("/", 1_000_000), disk("/mnt/media", 100)];
        space::report_volumes(&doc, "d", &disks).expect("reported");
        let held = |bytes| Trash {
            files: 1,
            bytes,
            oldest: 1,
        };
        assert!(too_big(&doc, &location("/mnt/media/Samples"), held(26)));
        assert!(!too_big(&doc, &location("/mnt/media/Samples"), held(25)));
        assert!(!too_big(&doc, &location("/mnt/mediathek"), held(26)));

        // A computer says the sum of those that are.
        for (id, path, bytes) in [
            ("a", "/mnt/media/Samples", 26),
            ("b", "/mnt/media/Video", 40),
            ("c", "/home/sam/Songs", 90),
        ] {
            let l = Location {
                id: id.into(),
                ..location(path)
            };
            space::add_location(&doc, &l).expect("added");
            set(&doc, id, held(bytes)).expect("written");
        }
        assert_eq!(to_empty(&doc, "d"), 66);
        assert_eq!(to_empty(&doc, "another"), 0);
    }
}
