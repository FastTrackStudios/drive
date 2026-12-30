//! Room on this computer's disk for what an app opens or saves
//! (docs/app-files.md, "A full disk").
//!
//! A file that will not fit is refused before a byte of it is fetched, with
//! the numbers. What was opened before and nobody holds any more goes first:
//! it can be fetched again. A disk that fills up meanwhile ends the fetch
//! with words to show.

use std::io::{Error, ErrorKind};
use std::path::Path;

use super::Apps;

/// Said of a write there was no room for.
pub(crate) const FULL: &str = "this computer's disk is full";

/// Left free for everything else on the disk (less on a small one): on one
/// with nothing left, programs crash and documents cannot be saved.
const SPARE: u64 = 1 << 30;

/// An error of this computer's disk, in words to show.
pub(crate) fn said(e: &Error) -> String {
    match e.kind() {
        ErrorKind::StorageFull | ErrorKind::QuotaExceeded => FULL.into(),
        _ => e.to_string(),
    }
}

/// How many bytes a disk with `free` of `total` lacks for `need` more.
fn lacks(need: u64, total: u64, free: u64) -> u64 {
    if need == 0 {
        return 0;
    }
    need.saturating_add(SPARE.min(total / 20))
        .saturating_sub(free)
}

fn gb(bytes: u64) -> String {
    match bytes {
        0..50_000_000 => format!("{} MB", bytes.div_ceil(1_000_000)),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

impl Apps {
    /// Room for `need` more bytes on the agent's disk, made by letting go of
    /// cached files no app holds when there is too little; else why not.
    pub(crate) fn has_room(&self, need: u64) -> Result<(), String> {
        let Some((total, free)) = self.space() else {
            return Ok(());
        };
        let lacks = lacks(need, total, free);
        let leases = self.a.leases.clone();
        if lacks == 0 || self.cache.free_up(lacks, &|h: &str| leases.holds_hash(h)) {
            return Ok(());
        }
        tracing::info!(
            apps.outcome = "no_room",
            apps.need = need,
            apps.free = free,
            "an app's file does not fit on this computer's disk"
        );
        Err(format!(
            "no room on this computer's disk: {} needed, {} free",
            gb(need),
            gb(free)
        ))
    }

    /// (total, free) bytes of the disk the agent's folder is on.
    fn space(&self) -> Option<(u64, u64)> {
        #[cfg(test)]
        if let Some(space) = *self.disk.lock().expect("disk") {
            return Some(space);
        }
        drive_files::room::space(&self.a.dir)
    }
}

/// After a fetch into `part` failed with `why`: what came stays for the next
/// one to go on from, but not on a disk that is full.
pub(crate) fn give_back(part: &Path, why: String) -> String {
    if !why.contains(FULL) {
        return why;
    }
    let _ = std::fs::remove_file(part);
    FULL.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1_000_000_000;

    #[test]
    fn a_disk_keeps_something_free() {
        assert_eq!(lacks(GB, 500 * GB, 100 * GB), 0);
        assert_eq!(lacks(0, 500 * GB, 0), 0, "nothing more to write");
        assert_eq!(lacks(4 * GB, 500 * GB, 4 * GB), SPARE);
        // A small disk keeps a twentieth of itself.
        assert_eq!(lacks(100, 1000, 120), 30);
        assert_eq!(lacks(u64::MAX, 1000, 0), u64::MAX);
    }

    #[test]
    fn a_full_disk_is_said_in_words_and_gets_its_room_back() {
        let d = tempfile::tempdir().unwrap();
        let part = d.path().join("a.part");
        std::fs::write(&part, b"some").unwrap();
        assert_eq!(
            give_back(&part, "the line dropped".into()),
            "the line dropped"
        );
        assert!(part.exists());
        let full = said(&Error::from(ErrorKind::StorageFull));
        assert_eq!(full, FULL);
        assert_eq!(give_back(&part, format!("Voyager: {full}")), FULL);
        assert!(!part.exists());
        assert_eq!(gb(1), "1 MB");
        assert_eq!(gb(6_000_000_000), "6.0 GB");
    }
}
