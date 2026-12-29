//! Room left on the disk that holds Drive's data. Background work that only
//! writes ahead of need (sidecars, media hashed ahead for serving) waits,
//! and a node keeps no more blobs ([`crate::blob::BlobStore::keeping_room`]),
//! while that disk is nearly full: on a full disk every
//! program writing to a mapped file dies of SIGBUS, Drive included
//! (battleship, 2026-12-06: 47 crashes in a row; the VPS, 2026-12-16 to 21:
//! 22,000). What is left is for the documents and the databases.

use std::path::Path;

const GIB: u64 = 1 << 30;

/// The free space kept for everything else on a disk of `total` bytes:
/// 5% of it, at least 2 GiB and at most 20 GiB.
pub fn floor(total: u64) -> u64 {
    (total / 20).clamp(2 * GIB, 20 * GIB)
}

/// The room on the disk holding `dir`, when it is below its [`floor`]:
/// `(available, total)` bytes. `None` when there is room, or the disk
/// would not say (the work goes on then, as before).
pub fn short(dir: &Path) -> Option<(u64, u64)> {
    below(dir, floor)
}

/// [`short`], for a floor of the caller's (of a disk's total bytes).
pub fn below(dir: &Path, floor: fn(u64) -> u64) -> Option<(u64, u64)> {
    let (total, available) = space(dir)?;
    (available < floor(total)).then_some((available, total))
}

/// Whether background work called `what` may write now; says why not.
pub fn allows(dir: &Path, what: &'static str) -> bool {
    match short(dir) {
        None => true,
        Some((available, total)) => {
            tracing::warn!(
                room.work = what,
                room.available_mb = available / (1 << 20),
                room.floor_mb = floor(total) / (1 << 20),
                room.dir = %dir.display(),
                "the disk is nearly full: background work waits"
            );
            false
        }
    }
}

/// (total, available) bytes of the file system holding `dir`.
#[cfg(unix)]
pub fn space(dir: &Path) -> Option<(u64, u64)> {
    let c = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).ok()?;
    // SAFETY: a valid C string and a zeroed out-parameter.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return None;
    }
    let unit = s.f_frsize as u64;
    Some((
        (s.f_blocks as u64).saturating_mul(unit),
        (s.f_bavail as u64).saturating_mul(unit),
    ))
}

/// Disk usage is unknown on platforms without statvfs.
#[cfg(not(unix))]
pub fn space(_dir: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_floor_is_five_percent_between_two_and_twenty_gib() {
        assert_eq!(floor(2000 * GIB), 20 * GIB, "a big disk keeps 20 GiB");
        assert_eq!(floor(256 * GIB), 256 * GIB / 20, "a laptop keeps 5%");
        assert_eq!(floor(16 * GIB), 2 * GIB, "a small disk keeps 2 GiB");
    }

    #[test]
    fn a_disk_with_room_lets_work_go_on() {
        let dir = tempfile::tempdir().expect("tempdir");
        // The test machine's disk may be nearly full: only check that the
        // answer agrees with the numbers the disk gives.
        let (total, available) = space(dir.path()).expect("statvfs");
        assert_eq!(short(dir.path()).is_some(), available < floor(total));
        assert_eq!(allows(dir.path(), "test"), short(dir.path()).is_none());
    }

    #[test]
    fn a_disk_that_does_not_answer_does_not_stop_work() {
        assert!(short(Path::new("/no/such/folder/anywhere")).is_none());
    }
}
