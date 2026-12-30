//! How much this device's `.drive-trash` folders hold, counted beside the
//! full pass and told to everyone ([`drive_files::trash`]): Drive fills them
//! and never empties them, so a disk must not fill up without a hint.

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use drive_files::trash::{self, Trash};

use crate::agent::Agent;
use crate::rules_fs::TRASH_DIR;

/// The files under these folders. A link is not followed, and what cannot
/// be read is left out.
fn sum(folders: &[PathBuf]) -> Trash {
    let is_folder = |p: &PathBuf| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir());
    let mut left: Vec<PathBuf> = folders.iter().filter(|p| is_folder(p)).cloned().collect();
    let mut held = Trash::default();
    while let Some(dir) = left.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            // Of the entry itself: a link's own.
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                left.push(entry.path());
            } else if meta.is_file() {
                // A rename into the trash is the last change to its record.
                held.add(meta.len() as i64, meta.ctime() * 1000);
            }
        }
    }
    held
}

/// A folder's trash.
pub fn folder(root: &Path) -> PathBuf {
    root.join(TRASH_DIR)
}

impl Agent {
    /// Count the trash of every location of this device, with those of the
    /// working copies in it, and record what changed. A location that is not
    /// there now (a disk that is out) keeps what was last counted.
    pub async fn report_trash(&self) {
        let mut folders: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for loc in self.my_locations() {
            let root = PathBuf::from(&loc.path);
            if loc.storage.is_empty() && root.is_dir() {
                folders.insert(loc.id, vec![folder(&root)]);
            }
        }
        for copy in self.my_working_copies() {
            if let (Some(of), Ok(root)) =
                (folders.get_mut(&copy.location), self.working_folder(&copy))
            {
                let own = folder(&root);
                if !of.contains(&own) {
                    of.push(own);
                }
            }
        }
        let counted = tokio::task::spawn_blocking(move || {
            let count = |(id, dirs): (String, Vec<PathBuf>)| (id, sum(&dirs));
            folders.into_iter().map(count).collect::<Vec<_>>()
        });
        let Ok(counted) = counted.await else {
            return;
        };
        let mut wrote = false;
        for (id, held) in counted {
            wrote |= trash::set(&self.space, &id, held).unwrap_or(false);
        }
        if wrote {
            self.commit_space();
        }
    }
}

/// `412 files, 38.0 GB, the first 88 days ago` (`None`: it is empty, or its
/// computer never said).
pub fn line(held: Option<Trash>, human: impl Fn(u64) -> String, now: i64) -> Option<String> {
    let held = held.filter(|t| t.files > 0)?;
    let files = if held.files == 1 {
        "1 file".to_string()
    } else {
        format!("{} files", held.files)
    };
    let days = (now - held.oldest).max(0) / 86_400_000;
    let since = match days {
        0 => "the first today".to_string(),
        1 => "the first yesterday".to_string(),
        n => format!("the first {n} days ago"),
    };
    Some(format!(
        "{files}, {}, {since}",
        human(held.bytes.max(0) as u64)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_of_a_trash_is_counted_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let trash = folder(dir.path());
        std::fs::create_dir_all(trash.join("Takes/Old")).unwrap();
        std::fs::write(trash.join("a.wav"), [0; 10]).unwrap();
        std::fs::write(trash.join("Takes/Old/b.wav"), [0; 5]).unwrap();
        std::fs::write(dir.path().join("kept.wav"), [0; 100]).unwrap();
        std::os::unix::fs::symlink(dir.path(), trash.join("out")).unwrap();
        let held = sum(&[trash, dir.path().join("none")]);
        assert_eq!((held.files, held.bytes), (2, 15));
        assert!(held.oldest > 0);
    }

    #[test]
    fn a_trash_that_is_a_link_is_not_looked_into() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("theirs"), [0; 9]).unwrap();
        std::os::unix::fs::symlink(outside.path(), folder(dir.path())).unwrap();
        assert_eq!(sum(&[folder(dir.path())]), Trash::default());
    }

    #[test]
    fn a_trash_says_how_much_and_since_when() {
        let human = |b: u64| format!("{b} B");
        const DAY: i64 = 86_400_000;
        let held = Trash {
            files: 412,
            bytes: 38,
            oldest: 2 * DAY,
        };
        let says = line(Some(held), human, 90 * DAY);
        assert_eq!(
            says.as_deref(),
            Some("412 files, 38 B, the first 88 days ago")
        );
        assert_eq!(line(Some(Trash::default()), human, DAY), None);
        assert_eq!(line(None, human, DAY), None);
    }
}
