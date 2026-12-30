//! The only file-system changes a rule makes on a computer, written so
//! that nothing is ever lost:
//!
//! - **Copies never overwrite.** A copy is written to a hidden temporary
//!   name beside its destination, checked byte for byte (its BLAKE3 against
//!   the original's), and only then given its name, by a hard link that
//!   fails if the name is taken (then " (2)", " (3)", … are tried).
//! - **Nothing is unlinked.** A "removed" original is renamed into the
//!   location's `.drive-trash` folder (a hidden folder the indexer skips),
//!   at its own relative path, under a free name. The only files ever
//!   unlinked are this module's own: its temporary names (the extra link
//!   once a copy has its real name, a copy that failed its check), and,
//!   from `.drive-trash`, the copy in the middle of two moves in a row.
//! - **What a person saves meanwhile wins.** A file that changed while it
//!   was copied for a move stays where it is, and the copy is not made.
//! - **A copy is on the disk before its original moves.** Its bytes, its
//!   name and every folder made for it are synced first, so a power cut
//!   leaves the file at one place or the other.
//! - **Undo checks first.** A copy is taken back (into `.drive-trash`) only
//!   while it is still what was copied.

use std::fs::Metadata;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use drive_rules::names::free_name;

/// The folder at a location's root where a rule's "removed" files go.
pub const TRASH_DIR: &str = ".drive-trash";

/// The BLAKE3 of a file, or of a folder (every file's relative path and
/// hash, in order), so a bundle is checked as a whole.
pub fn full_hash(p: &Path) -> io::Result<String> {
    let meta = std::fs::symlink_metadata(p)?;
    if meta.is_file() {
        return drive_files::hash::of_file(p);
    }
    if !meta.is_dir() {
        return Err(io::Error::other("not a file or folder"));
    }
    let mut h = blake3::Hasher::new();
    let mut stack = vec![PathBuf::new()];
    let mut files = Vec::new();
    while let Some(rel) = stack.pop() {
        for e in std::fs::read_dir(p.join(&rel))? {
            let e = e?;
            let r = rel.join(e.file_name());
            let t = e.file_type()?;
            if t.is_dir() {
                stack.push(r);
            } else if t.is_file() {
                files.push(r);
            }
        }
    }
    files.sort();
    for r in files {
        h.update(r.to_string_lossy().as_bytes());
        h.update(&[0]);
        h.update(drive_files::hash::of_file(&p.join(&r))?.as_bytes());
        h.update(&[0]);
    }
    Ok(h.finalize().to_hex().to_string())
}

/// `root/rel` for a relative path that came from elsewhere (the synced
/// journal): refused unless it is plain names only (no `..`, `.`, root
/// or drive prefix) and nothing along it under `root` is a symlink, so it
/// can never lead outside `root`.
pub fn under(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut p = root.to_path_buf();
    for c in Path::new(rel).components() {
        let std::path::Component::Normal(name) = c else {
            return Err(format!("{rel} is not a path inside the folder"));
        };
        p.push(name);
        if std::fs::symlink_metadata(&p).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(format!("{rel} goes through a symlink; it is left alone"));
        }
    }
    // `components()` drops a lone `.` in the middle; refuse it too.
    if rel.split('/').any(|s| s == "." || s == "..") {
        return Err(format!("{rel} is not a path inside the folder"));
    }
    Ok(p)
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Everything at `p`: itself (as `""`) and, in a folder, what is in it,
/// by path; links as links.
fn contents(p: &Path) -> io::Result<Vec<(PathBuf, Metadata)>> {
    let top = std::fs::symlink_metadata(p)?;
    let mut folders = Vec::new();
    if top.is_dir() {
        folders.push(PathBuf::new());
    }
    let mut out = vec![(PathBuf::new(), top)];
    while let Some(folder) = folders.pop() {
        for e in std::fs::read_dir(p.join(&folder))? {
            let e = e?;
            let (rel, meta) = (folder.join(e.file_name()), e.metadata()?);
            if meta.is_dir() {
                folders.push(rel.clone());
            }
            out.push((rel, meta));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// A bundle's symbolic links and where they lead ([`full_hash`] leaves
/// them out, and what it makes of a folder is in the journal's undos).
fn links(p: &Path) -> io::Result<Vec<(PathBuf, PathBuf)>> {
    contents(p)?
        .into_iter()
        .filter(|(_, meta)| meta.file_type().is_symlink())
        .map(|(rel, _)| std::fs::read_link(p.join(&rel)).map(|to| (rel, to)))
        .collect()
}

/// How big each file at `p` is.
fn sizes(p: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    Ok(contents(p)?
        .into_iter()
        .filter(|(_, meta)| !meta.is_dir())
        .map(|(rel, meta)| (rel, meta.len()))
        .collect())
}

/// What shows that a file, or anything in a bundle, was written since:
/// each file's size and modified time.
#[derive(Debug, PartialEq, Eq)]
struct Stamp(Vec<(PathBuf, u64, Option<SystemTime>)>);

fn stamp(p: &Path) -> io::Result<Stamp> {
    Ok(Stamp(
        contents(p)?
            .into_iter()
            .filter(|(_, meta)| !meta.is_dir())
            .map(|(rel, meta)| (rel, meta.len(), meta.modified().ok()))
            .collect(),
    ))
}

/// When anything in a bundle was last written.
pub fn last_written(p: &Path) -> Option<SystemTime> {
    let Stamp(files) = stamp(p).ok()?;
    files.into_iter().filter_map(|(_, _, at)| at).max()
}

/// Whether what is at `p` is still as it `was`, or why not.
fn unchanged(p: &Path, was: &Stamp) -> Result<(), String> {
    match stamp(p) {
        Ok(now) if now == *was => Ok(()),
        Ok(_) => Err("it was saved while it was moved; it stays where it is".into()),
        Err(e) => Err(format!("it cannot be read any more ({e})")),
    }
}

#[cfg(test)]
thread_local! {
    /// The folders synced on this thread, in order.
    static SYNCED: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// What a folder holds, by name, onto the disk: a file newly named in it is
/// still there after a power cut. An error only when the disk fails or is
/// full: some file systems cannot do this for a folder, and are left to it.
fn sync_folder(dir: &Path) -> io::Result<()> {
    #[cfg(test)]
    SYNCED.with(|s| s.borrow_mut().push(dir.to_path_buf()));
    match std::fs::File::open(dir).and_then(|f| f.sync_all()) {
        Err(e)
            if matches!(
                e.raw_os_error(),
                Some(libc::EIO | libc::ENOSPC | libc::EDQUOT)
            ) =>
        {
            Err(e)
        }
        _ => Ok(()),
    }
}

/// `create_dir_all`, each folder it makes synced into the one it is in.
fn make_folder(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    if let Some(parent) = dir.parent() {
        make_folder(parent)?;
    }
    match std::fs::create_dir(dir) {
        Ok(()) => dir.parent().map_or(Ok(()), sync_folder),
        Err(_) if dir.is_dir() => Ok(()),
        Err(e) => Err(e),
    }
}

/// Copy a file, a link or a folder with all it holds, to a name that is
/// not taken, and sync it. Who may read, write and run it goes with it,
/// where the file system can say so.
fn copy_into(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = std::fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        return std::os::unix::fs::symlink(std::fs::read_link(src)?, dst);
    }
    let mode = std::fs::Permissions::from_mode(meta.permissions().mode() & 0o777);
    if meta.is_dir() {
        std::fs::create_dir(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy_into(&e.path(), &dst.join(e.file_name()))?;
        }
        sync_folder(dst)?;
        // Last: a folder nobody may write to had to be filled first.
        let _ = std::fs::set_permissions(dst, mode);
        return Ok(());
    }
    if !meta.is_file() {
        return Err(io::Error::other(format!(
            "{} is not a file, a folder or a link",
            src.display()
        )));
    }
    // create_new: never over anything.
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    let mut inp = std::fs::File::open(src)?;
    io::copy(&mut inp, &mut out)?;
    let _ = out.set_permissions(mode);
    if let Ok(m) = meta.modified() {
        let _ = out.set_modified(m);
    }
    out.sync_all()
}

fn temp_beside(dir: &Path, name: &str) -> PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    dir.join(format!(".{name}.drive-copy-{}-{n:x}", std::process::id()))
}

fn remove_own_temp(p: &Path) {
    // Only ever called on a name `temp_beside` made.
    if std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()) {
        let _ = std::fs::remove_dir_all(p);
    } else {
        let _ = std::fs::remove_file(p);
    }
}

/// Give a checked temporary its name in `dir`: a free one, never over
/// anything. Returns the final path.
fn place(tmp: &Path, dir: &Path, name: &str) -> io::Result<PathBuf> {
    let is_dir = std::fs::symlink_metadata(tmp)?.is_dir();
    loop {
        let free = free_name(name, |n| exists(&dir.join(n)));
        let fin = dir.join(&free);
        if is_dir {
            // A folder: renamed only while the name is free (rename over a
            // non-empty folder fails; over nothing it is the placement).
            match rename_noreplace(tmp, &fin) {
                Ok(()) => return Ok(fin),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        match std::fs::hard_link(tmp, &fin) {
            Ok(()) => {
                remove_own_temp(tmp);
                return Ok(fin);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // A file system without hard links: rename while free.
                match rename_noreplace(tmp, &fin) {
                    Ok(()) => return Ok(fin),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

/// Rename `from` to `to` only if nothing is at `to`: `AlreadyExists`
/// otherwise. A plain rename replaces an empty folder (or, for a file, any
/// file) that appeared at `to` after it was checked (drive#63). Where the
/// system cannot refuse atomically, it checks first.
pub(crate) fn rename_noreplace(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c = |p: &Path| {
            CString::new(p.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL in a path"))
        };
        let (a, b) = (c(from)?, c(to)?);
        // SAFETY: both are NUL-terminated paths that outlive the call.
        #[cfg(target_os = "linux")]
        let r = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                a.as_ptr(),
                libc::AT_FDCWD,
                b.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        // SAFETY: as above.
        #[cfg(target_os = "macos")]
        let r = unsafe { libc::renamex_np(a.as_ptr(), b.as_ptr(), libc::RENAME_EXCL) };
        if r == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        match e.raw_os_error() {
            // A file system (or kernel) that cannot: check, then rename.
            Some(libc::EINVAL) | Some(libc::ENOSYS) | Some(libc::ENOTSUP) => {}
            _ => return Err(e),
        }
    }
    if exists(to) {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    std::fs::rename(from, to)
}

/// Copy `src` (a file or a bundle folder) into `dir` as `name` (or a free
/// name beside it), verified byte for byte, and on the disk by its name
/// when this returns. Returns the copy's path and the BLAKE3 both share.
pub fn copy_verified(src: &Path, dir: &Path, name: &str) -> Result<(PathBuf, String), String> {
    copy_with(src, dir, name, || Ok(()))
}

/// [`copy_verified`], asking `last` when the copy is checked and has no
/// name yet: refused there, nothing was made.
fn copy_with(
    src: &Path,
    dir: &Path,
    name: &str,
    last: impl FnOnce() -> Result<(), String>,
) -> Result<(PathBuf, String), String> {
    let want = full_hash(src).map_err(|e| format!("reading {}: {e}", src.display()))?;
    make_folder(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = temp_beside(dir, name);
    if let Err(e) = copy_into(src, &tmp) {
        remove_own_temp(&tmp);
        return Err(format!("copying: {e}"));
    }
    let same = full_hash(&tmp).is_ok_and(|got| got == want)
        && matches!((links(&tmp), links(src)), (Ok(got), Ok(want)) if got == want);
    if !same {
        remove_own_temp(&tmp);
        return Err(
            "the copy did not match the original byte for byte; nothing was changed".into(),
        );
    }
    if let Err(why) = last() {
        remove_own_temp(&tmp);
        return Err(why);
    }
    let fin = place(&tmp, dir, name).map_err(|e| {
        remove_own_temp(&tmp);
        format!("naming the copy: {e}")
    })?;
    sync_folder(dir).map_err(|e| format!("the copy is not safe on its disk ({e})"))?;
    Ok((fin, want))
}

/// What `src` holds, already in `dir` as `name` or one of the names a clash
/// gives (" (2)", " (3)", …): a copy made before, by whoever made it.
pub fn copy_there(src: &Path, dir: &Path, name: &str) -> Option<PathBuf> {
    let size = sizes(src).ok()?;
    let mut hash = None;
    let mut looked: Vec<String> = Vec::new();
    loop {
        let next = free_name(name, |n| looked.iter().any(|l| l == n));
        let there = dir.join(&next);
        if !exists(&there) {
            return None;
        }
        if sizes(&there).is_ok_and(|s| s == size) {
            if hash.is_none() {
                hash = Some(full_hash(src).ok()?);
            }
            if full_hash(&there).ok() == hash {
                return Some(there);
            }
        }
        looked.push(next);
    }
}

/// What a move came to.
pub struct Moved {
    pub copy: PathBuf,
    /// The BLAKE3 the copy and the original share.
    pub full: String,
    /// Where the original is in `.drive-trash`, or why it stays where it was.
    pub trashed: Result<String, String>,
}

/// Move `root/rel` into `dir` as `name` (or a free name beside it): a
/// verified copy, and only then the original into `.drive-trash` (never
/// unlinked). One that was saved meanwhile stays, and nothing is made: the
/// newer version must not go to `.drive-trash` in place of the older.
pub fn move_verified(root: &Path, rel: &str, dir: &Path, name: &str) -> Result<Moved, String> {
    move_checked(root, rel, dir, name, || ())
}

/// [`move_verified`]; `copied` runs once the copy is made, and stands for
/// whatever a person does meanwhile.
fn move_checked(
    root: &Path,
    rel: &str,
    dir: &Path,
    name: &str,
    copied: impl FnOnce(),
) -> Result<Moved, String> {
    let src = under(root, rel)?;
    let was = stamp(&src).map_err(|e| format!("reading {rel}: {e}"))?;
    let (copy, full) = copy_with(&src, dir, name, || {
        copied();
        unchanged(&src, &was)
    })?;
    Ok(Moved {
        copy,
        full,
        trashed: trash_unchanged(root, rel, &was),
    })
}

/// [`to_trash`] for a file that is still as it `was`; one written through
/// a file still open, just as it is renamed, is put back.
fn trash_unchanged(root: &Path, rel: &str, was: &Stamp) -> Result<String, String> {
    unchanged(&under(root, rel)?, was)?;
    let trashed = to_trash(root, rel)?;
    if let Err(why) = unchanged(&under(root, &trashed)?, was) {
        restore(root, &trashed, rel)?;
        return Err(why);
    }
    Ok(trashed)
}

/// Write bytes (already checked against `hash` by whoever fetched them)
/// into `dir` as `name` or a free name beside it, checked again on disk.
pub fn write_verified(bytes: &[u8], hash: &str, dir: &Path, name: &str) -> Result<PathBuf, String> {
    make_folder(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = temp_beside(dir, name);
    let written = (|| -> io::Result<()> {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    if let Err(e) = written {
        remove_own_temp(&tmp);
        return Err(format!("writing: {e}"));
    }
    if full_hash(&tmp).ok().as_deref() != Some(hash) {
        remove_own_temp(&tmp);
        return Err("the copy did not match its hash; nothing was changed".into());
    }
    let fin = place(&tmp, dir, name).map_err(|e| {
        remove_own_temp(&tmp);
        format!("naming the copy: {e}")
    })?;
    sync_folder(dir).map_err(|e| format!("the copy is not safe on its disk ({e})"))?;
    Ok(fin)
}

/// Move `root/rel` into `root/.drive-trash/rel` (a free name there).
/// Renames only: if that cannot be done (another file system), it stays
/// where it is and this says so. Returns the path inside `root`.
pub fn to_trash(root: &Path, rel: &str) -> Result<String, String> {
    let src = under(root, rel)?;
    if !exists(&src) {
        return Err(format!("{rel} is not there"));
    }
    let (folder, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    let dir = under(root, &format!("{TRASH_DIR}/{folder}"))?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let free = free_name(name, |n| exists(&dir.join(n)));
    std::fs::rename(&src, dir.join(&free))
        .map_err(|e| format!("moving {rel} into {TRASH_DIR}: {e}"))?;
    Ok(if folder.is_empty() {
        format!("{TRASH_DIR}/{free}")
    } else {
        format!("{TRASH_DIR}/{folder}/{free}")
    })
}

/// Move again a file a rule's move just made (`root/rel`, the verified
/// copy of an original now at `orig_root/trashed`, both `full`), so that
/// consecutive moves of one file keep one original in `.drive-trash`, not
/// one per move:
///
/// - in the same location (`to_root == root`) it is renamed, never over
///   anything;
/// - elsewhere it is copied (verified), and the earlier copy goes only
///   once the original in `.drive-trash` is checked to still be `full`
///   (the new copy is too): never the only copy of anything. If that
///   check fails it stays in `.drive-trash` as any other original. One
///   saved meanwhile stays where it is, as in [`move_verified`].
///
/// Returns the new copy's path, and where the earlier copy went if it was
/// kept in `.drive-trash` (then the move is undone on its own).
pub fn move_again(
    root: &Path,
    rel: &str,
    to_root: &Path,
    folder: &str,
    name: &str,
    original: (&Path, &str, &str),
) -> Result<(PathBuf, Option<String>), String> {
    move_again_checked(root, rel, to_root, folder, name, original, || ())
}

/// [`move_again`]; `copied` as in [`move_checked`].
fn move_again_checked(
    root: &Path,
    rel: &str,
    to_root: &Path,
    folder: &str,
    name: &str,
    original: (&Path, &str, &str),
    copied: impl FnOnce(),
) -> Result<(PathBuf, Option<String>), String> {
    let (orig_root, trashed, full) = original;
    let src = under(root, rel)?;
    let dir = under(to_root, folder)?;
    if root == to_root {
        make_folder(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        loop {
            let fin = dir.join(free_name(name, |n| exists(&dir.join(n))));
            match rename_noreplace(&src, &fin) {
                Ok(()) => return Ok((fin, None)),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("moving {rel}: {e}")),
            }
        }
    }
    let was = stamp(&src).map_err(|e| format!("reading {rel}: {e}"))?;
    let (copy, got) = copy_with(&src, &dir, name, || {
        copied();
        unchanged(&src, &was)
    })?;
    let original_kept = under(orig_root, trashed)
        .ok()
        .and_then(|p| full_hash(&p).ok())
        .is_some_and(|h| h == full);
    let trashed = trash_unchanged(root, rel, &was)
        .map_err(|why| format!("copied to {folder}/{name} too: {why}"))?;
    if got == full && original_kept {
        // A copy of a copy, with the original kept: the middle one goes.
        let middle = under(root, &trashed)?;
        let gone = if std::fs::symlink_metadata(&middle).is_ok_and(|m| m.is_dir()) {
            std::fs::remove_dir_all(&middle)
        } else {
            std::fs::remove_file(&middle)
        };
        if gone.is_ok() {
            return Ok((copy, None));
        }
    }
    Ok((copy, Some(trashed)))
}

/// Put `root/from` back at `root/to` (or a free name beside it). Returns
/// where it went (inside `root`).
pub fn restore(root: &Path, from: &str, to: &str) -> Result<String, String> {
    let src = under(root, from)?;
    if !exists(&src) {
        return Err(format!("{from} is no longer there"));
    }
    under(root, to)?;
    let (folder, name) = to.rsplit_once('/').unwrap_or(("", to));
    let dir = under(root, folder)?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let free = free_name(name, |n| exists(&dir.join(n)));
    std::fs::rename(&src, dir.join(&free)).map_err(|e| format!("putting {to} back: {e}"))?;
    Ok(if folder.is_empty() {
        free
    } else {
        format!("{folder}/{free}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(p: &Path, s: &str) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, s).unwrap();
    }

    fn read(p: &Path) -> String {
        std::fs::read_to_string(p).unwrap()
    }

    /// Everything under a folder, as (relative path, contents).
    fn all(root: &Path) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.push((
                        p.strip_prefix(root).unwrap().to_string_lossy().into_owned(),
                        read(&p),
                    ));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn consecutive_moves_keep_one_original() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        write(&a.join("in/take.wav"), "TAKE");
        // A rename: the verified copy, the original into .drive-trash.
        let (c1, full) =
            copy_verified(&a.join("in/take.wav"), &a.join("in"), "2026 take.wav").unwrap();
        let trashed = to_trash(&a, "in/take.wav").unwrap();
        // …then a move in the same location: a rename, nothing more kept.
        let (c2, kept) = move_again(
            &a,
            &rel(&a, &c1),
            &a,
            "Mixes",
            "2026 take.wav",
            (&a, &trashed, &full),
        )
        .unwrap();
        assert_eq!(kept, None);
        assert_eq!(
            all(&a),
            vec![
                (".drive-trash/in/take.wav".into(), "TAKE".into()),
                ("Mixes/2026 take.wav".into(), "TAKE".into()),
            ]
        );
        // …then to another location: copied, the middle copy gone, the
        // original still in a's .drive-trash.
        let (c3, kept) = move_again(
            &a,
            &rel(&a, &c2),
            &b,
            "Archive",
            "2026 take.wav",
            (&a, &trashed, &full),
        )
        .unwrap();
        assert_eq!(kept, None);
        assert_eq!(read(&c3), "TAKE");
        assert_eq!(
            all(&a),
            vec![(".drive-trash/in/take.wav".into(), "TAKE".into())]
        );
        // The original changed in .drive-trash (or is gone): nothing is
        // removed, the middle copy is kept in .drive-trash instead.
        write(&b.join("x/one.wav"), "ONE");
        let (c4, full4) = copy_verified(&b.join("x/one.wav"), &b.join("x"), "two.wav").unwrap();
        let t4 = to_trash(&b, "x/one.wav").unwrap();
        std::fs::write(b.join(&t4), "EDITED").unwrap();
        let (_, kept) =
            move_again(&b, &rel(&b, &c4), &a, "", "two.wav", (&b, &t4, &full4)).unwrap();
        assert_eq!(kept.as_deref(), Some(".drive-trash/x/two.wav"));
        assert_eq!(read(&b.join(".drive-trash/x/two.wav")), "ONE");
    }

    fn rel(root: &Path, p: &Path) -> String {
        p.strip_prefix(root).unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn a_copy_never_overwrites_and_is_verified() {
        let t = tempfile::tempdir().unwrap();
        let src = t.path().join("in/take.wav");
        write(&src, "new take");
        write(&t.path().join("out/take.wav"), "OLD TAKE");
        write(&t.path().join("out/take (2).wav"), "OLDER");
        let (fin, h) = copy_verified(&src, &t.path().join("out"), "take.wav").unwrap();
        assert_eq!(fin, t.path().join("out/take (3).wav"));
        assert_eq!(read(&fin), "new take");
        assert_eq!(h, drive_files::hash::of_bytes(b"new take"));
        // The taken names still hold what they held; the original is there.
        assert_eq!(read(&t.path().join("out/take.wav")), "OLD TAKE");
        assert_eq!(read(&t.path().join("out/take (2).wav")), "OLDER");
        assert_eq!(read(&src), "new take");
        // No temporary is left behind.
        assert_eq!(all(&t.path().join("out")).len(), 3);
    }

    #[test]
    fn a_bundle_is_copied_and_checked_whole() {
        let t = tempfile::tempdir().unwrap();
        let b = t.path().join("Song.logicx");
        write(&b.join("Alternatives/000/ProjectData"), "data");
        write(&b.join("Resources/x"), "x");
        let (fin, h) = copy_verified(&b, &t.path().join("out"), "Song.logicx").unwrap();
        assert_eq!(full_hash(&fin).unwrap(), h);
        assert_eq!(all(&fin), all(&b));
        let (again, _) = copy_verified(&b, &t.path().join("out"), "Song.logicx").unwrap();
        assert_eq!(again, t.path().join("out/Song (2).logicx"));
    }

    #[test]
    fn written_bytes_must_match_their_hash() {
        let t = tempfile::tempdir().unwrap();
        let err = write_verified(b"abc", "not-the-hash", t.path(), "a.txt").unwrap_err();
        assert!(err.contains("did not match"));
        assert!(all(t.path()).is_empty(), "nothing left behind");
        let p = write_verified(
            b"abc",
            &drive_files::hash::of_bytes(b"abc"),
            t.path(),
            "a.txt",
        )
        .unwrap();
        assert_eq!(read(&p), "abc");
    }

    #[test]
    fn synced_paths_stay_under_the_root() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path().join("loc");
        let outside = t.path().join("outside");
        write(&root.join("in/a.wav"), "A");
        write(&outside.join("secret"), "S");
        assert_eq!(under(&root, "in/a.wav").unwrap(), root.join("in/a.wav"));
        assert_eq!(under(&root, "").unwrap(), root);
        for bad in [
            "../outside/secret",
            "in/../../outside/secret",
            "./in/a.wav",
            "/etc/passwd",
            &outside.join("secret").to_string_lossy(),
        ] {
            assert!(under(&root, bad).is_err(), "{bad} was let through");
        }
        // A symlink inside the root does not lead out of it.
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        assert!(under(&root, "link/secret").is_err());
        assert!(under(&root, "link").is_err());
        // Trash and restore refuse the same paths and touch nothing.
        assert!(to_trash(&root, "../outside/secret").is_err());
        assert!(to_trash(&root, "link/secret").is_err());
        assert!(restore(&root, "../outside/secret", "in/s").is_err());
        assert!(restore(&root, "in/a.wav", "../outside/a.wav").is_err());
        assert!(restore(&root, "in/a.wav", "link/a.wav").is_err());
        assert_eq!(read(&outside.join("secret")), "S");
        assert_eq!(read(&root.join("in/a.wav")), "A");
        assert!(!outside.join("a.wav").exists());
        // A trash folder replaced by a symlink is not followed either.
        std::fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&outside, root.join(TRASH_DIR)).unwrap();
        assert!(to_trash(&root, "in/a.wav").is_err());
        assert_eq!(read(&root.join("in/a.wav")), "A");
    }

    #[test]
    fn trash_is_a_rename_and_restore_never_overwrites() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        write(&root.join("in/a.wav"), "A");
        write(&root.join(".drive-trash/in/a.wav"), "earlier A");
        let trashed = to_trash(root, "in/a.wav").unwrap();
        assert_eq!(trashed, ".drive-trash/in/a (2).wav");
        assert_eq!(read(&root.join(&trashed)), "A");
        assert_eq!(read(&root.join(".drive-trash/in/a.wav")), "earlier A");
        assert!(!root.join("in/a.wav").exists());
        // Something new took its name meanwhile: it comes back beside it.
        write(&root.join("in/a.wav"), "someone else's");
        let back = restore(root, &trashed, "in/a.wav").unwrap();
        assert_eq!(back, "in/a (2).wav");
        assert_eq!(read(&root.join("in/a.wav")), "someone else's");
        assert_eq!(read(&root.join("in/a (2).wav")), "A");
        // Every byte that was ever there is still somewhere.
        let contents: Vec<String> = all(root).into_iter().map(|(_, c)| c).collect();
        for c in ["A", "earlier A", "someone else's"] {
            assert!(contents.iter().any(|x| x == c), "{c} is gone: {contents:?}");
        }
    }

    #[test]
    fn rename_noreplace_keeps_a_folder_that_appeared_at_the_name() {
        let d = tempfile::tempdir().unwrap();
        let (from, to) = (d.path().join("tmp"), d.path().join("Song.logicx"));
        std::fs::create_dir(&from).unwrap();
        std::fs::write(from.join("a"), b"new").unwrap();
        // Another writer made the bundle (still empty) after the check: a
        // plain rename would replace it.
        std::fs::create_dir(&to).unwrap();
        let e = rename_noreplace(&from, &to).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists);
        assert!(from.join("a").exists() && std::fs::read_dir(&to).unwrap().next().is_none());

        let file = d.path().join("f");
        std::fs::write(&file, b"x").unwrap();
        std::fs::write(d.path().join("g"), b"keep").unwrap();
        assert!(rename_noreplace(&file, &d.path().join("g")).is_err());
        assert_eq!(std::fs::read(d.path().join("g")).unwrap(), b"keep");
        rename_noreplace(&file, &d.path().join("h")).unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn a_file_saved_while_it_is_moved_stays_where_it_is() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        write(&a.join("in/mix.wav"), "OLD");
        std::fs::create_dir_all(&b).unwrap();
        let src = a.join("in/mix.wav");
        let saved = || std::fs::write(&src, "NEWER").unwrap();
        assert!(move_checked(&a, "in/mix.wav", &b, "mix.wav", saved).is_err());
        assert_eq!(all(&a), vec![("in/mix.wav".into(), "NEWER".into())]);
        assert!(all(&b).is_empty(), "the older version took its place");

        // A bundle, saved inside.
        write(&a.join("Song.logicx/Alternatives/ProjectData"), "OLD");
        let inside = a.join("Song.logicx/Alternatives/ProjectData");
        let saved = || std::fs::write(&inside, "NEWER").unwrap();
        assert!(move_checked(&a, "Song.logicx", &b, "Song.logicx", saved).is_err());
        assert_eq!(read(&inside), "NEWER");
        assert!(all(&b).is_empty());

        // Left alone: moved, the original in .drive-trash.
        let m = move_verified(&a, "in/mix.wav", &b, "mix.wav").unwrap();
        assert_eq!(read(&m.copy), "NEWER");
        assert_eq!(m.full, full_hash(&m.copy).unwrap());
        assert_eq!(m.trashed.as_deref(), Ok(".drive-trash/in/mix.wav"));
        assert!(!src.exists());
    }

    #[test]
    fn a_file_saved_between_two_moves_is_never_unlinked() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        write(&a.join("in/mix.wav"), "OLD");
        std::fs::create_dir_all(&b).unwrap();
        let first = move_verified(&a, "in/mix.wav", &a.join("in"), "final mix.wav").unwrap();
        let trashed = first.trashed.unwrap();
        let saved = || std::fs::write(&first.copy, "NEWER").unwrap();
        let again = move_again_checked(
            &a,
            "in/final mix.wav",
            &b,
            "",
            "final mix.wav",
            (&a, &trashed, &first.full),
            saved,
        );
        assert!(again.is_err());
        assert_eq!(read(&first.copy), "NEWER");
        assert_eq!(read(&a.join(&trashed)), "OLD");
        assert!(all(&b).is_empty());
    }

    #[test]
    fn a_file_saved_since_it_was_looked_at_is_not_trashed() {
        let t = tempfile::tempdir().unwrap();
        write(&t.path().join("in/mix.wav"), "OLD");
        let was = stamp(&t.path().join("in/mix.wav")).unwrap();
        write(&t.path().join("in/mix.wav"), "NEWER");
        assert!(trash_unchanged(t.path(), "in/mix.wav", &was).is_err());
        assert_eq!(all(t.path()), vec![("in/mix.wav".into(), "NEWER".into())]);
    }

    #[test]
    fn a_copy_is_on_the_disk_by_name_before_its_original_moves() {
        let t = tempfile::tempdir().unwrap();
        let root = t.path();
        write(&root.join("in/mix.wav"), "MIX");
        write(&root.join("in/Song.logicx/Alternatives/000/Data"), "DATA");
        let synced = || SYNCED.with(|s| std::mem::take(&mut *s.borrow_mut()));
        synced();
        copy_verified(&root.join("in/mix.wav"), &root.join("out/new"), "mix.wav").unwrap();
        // The folders made for it, by the one each is in; then its name.
        assert_eq!(
            synced(),
            [root.to_path_buf(), root.join("out"), root.join("out/new")]
        );
        // Every folder in a bundle, then its own name.
        copy_verified(
            &root.join("in/Song.logicx"),
            &root.join("out"),
            "Song.logicx",
        )
        .unwrap();
        let of_bundle = synced();
        assert_eq!(of_bundle.len(), 4, "{of_bundle:?}");
        assert_eq!(of_bundle.last(), Some(&root.join("out")));
        // What came from another computer too.
        let hash = drive_files::hash::of_bytes(b"abc");
        write_verified(b"abc", &hash, &root.join("out"), "a.txt").unwrap();
        assert_eq!(synced(), [root.join("out")]);
    }

    #[test]
    fn a_bundle_keeps_its_links_and_what_may_be_run() {
        use std::os::unix::fs::symlink;
        let t = tempfile::tempdir().unwrap();
        let app = t.path().join("Synth.vst3");
        write(&app.join("Contents/run"), "#!");
        let run = |p: &Path| p.join("Contents/run");
        std::fs::set_permissions(run(&app), std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink("Contents", app.join("Current")).unwrap();
        symlink("nowhere", app.join("Broken")).unwrap();
        let (copy, _) = copy_verified(&app, &t.path().join("out"), "Synth.vst3").unwrap();
        assert_eq!(
            std::fs::read_link(copy.join("Current")).unwrap(),
            Path::new("Contents")
        );
        assert_eq!(links(&copy).unwrap(), links(&app).unwrap());
        let mode = std::fs::metadata(run(&copy)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
        // What cannot be copied is said, not left out.
        let socket = std::os::unix::net::UnixListener::bind(app.join("s")).unwrap();
        assert!(copy_verified(&app, &t.path().join("out"), "Synth.vst3").is_err());
        drop(socket);
        assert_eq!(std::fs::read_dir(t.path().join("out")).unwrap().count(), 1);
    }

    #[test]
    fn an_earlier_copy_is_known_by_what_it_holds() {
        let t = tempfile::tempdir().unwrap();
        let (src, out) = (t.path().join("in/mix.wav"), t.path().join("out"));
        write(&src, "MIX");
        assert_eq!(copy_there(&src, &out, "mix.wav"), None);
        write(&out.join("mix.wav"), "ANO");
        assert_eq!(copy_there(&src, &out, "mix.wav"), None);
        let (copy, _) = copy_verified(&src, &out, "mix.wav").unwrap();
        assert_eq!(copy, out.join("mix (2).wav"));
        assert_eq!(copy_there(&src, &out, "mix.wav"), Some(copy));
    }
}
