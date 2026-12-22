//! This device's own disks under `Devices/`, straight from the disk.
//!
//! A name is looked at itself, never found in its folder's listing: that
//! listing was made (and every link in it followed) for each name asked
//! for, seconds at a time in `/nix/store` (400 000 entries).

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use drive_proto::{DirEntry, Root};
use fuser::{Errno, FileType};

use super::{DevicesFs, Node, guarded, kind_of};

impl DevicesFs {
    /// `rel` on this device's disk `root`.
    pub(super) fn here(&self, device: String, root: Root, rel: &str) -> Result<Node, Errno> {
        if guarded(&self.guard, Path::new(&root.mount), rel) {
            return Err(Errno::ENOENT);
        }
        let (dir, name) = rel.rsplit_once('/').unwrap_or(("", rel));
        let rules = self.rules()?;
        let real = self.local_path(&root, dir)?.join(name);
        if rules.deny.contains(&real) {
            return Err(Errno::ENOENT);
        }
        let m = std::fs::symlink_metadata(&real).map_err(|e| errno_of_io(&e))?;
        if m.file_type().is_symlink() {
            // One that leads to where browsing never goes is not shown.
            let to = crate::browse::follow(&real, &rules.deny).ok_or(Errno::ENOENT)?;
            let disks = self.disks(&device)?;
            let to = link_within(&disks, &root, dir, &to).ok_or(Errno::ENOENT)?;
            return Ok(Node::Link(to));
        }
        let mtime = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as i64);
        Ok(Node::DiskEntry {
            entry: DirEntry {
                name: name.to_string(),
                dir: m.is_dir(),
                size: if m.is_dir() { 0 } else { m.len() },
                mtime,
                link: false,
            },
            device,
            root,
            rel: rel.to_string(),
        })
    }

    /// What is in folder `rel` of this device's disk `root`: names and
    /// kinds, as the disk lists them.
    pub(super) fn list_here(
        &self,
        root: &Root,
        rel: &str,
    ) -> Result<Vec<(String, FileType)>, Errno> {
        let dir = self.local_path(root, rel)?;
        let rules = self.rules()?;
        let named = Path::new(&root.mount).join(rel);
        let mut out = Vec::new();
        for e in std::fs::read_dir(&dir).map_err(|e| errno_of_io(&e))? {
            let Ok(e) = e else { continue };
            // A name that is not text could not be asked for by it.
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            let path = e.path();
            // Drive's own mount points are never shown (nor entered).
            if rules.deny.contains(&path) || self.guard.contains(&named.join(&name)) {
                continue;
            }
            let kind = match e.file_type() {
                Ok(t) if t.is_symlink() => {
                    if crate::browse::follow(&path, &rules.deny).is_none() {
                        continue;
                    }
                    FileType::Symlink
                }
                Ok(t) => kind_of(t.is_dir()),
                Err(_) => FileType::RegularFile,
            };
            out.push((name, kind));
        }
        Ok(out)
    }

    /// File `rel` of this device's disk `root`, opened to be read.
    pub(super) fn open_here(&self, root: &Root, rel: &str) -> Result<File, Errno> {
        let path = self.local_path(root, rel)?;
        let f = crate::browse::open_read_only(&path).map_err(|e| errno_of_io(&e))?;
        if !f.metadata().is_ok_and(|m| m.is_file()) {
            return Err(Errno::EISDIR);
        }
        Ok(f)
    }
}

/// Up to `size` bytes of `f` from `offset`.
pub(super) fn read_from(f: &File, offset: u64, size: u32) -> Result<Vec<u8>, Errno> {
    let mut buf = vec![0u8; size as usize];
    let n = f.read_at(&mut buf, offset).map_err(|_| Errno::EIO)?;
    buf.truncate(n);
    Ok(buf)
}

fn errno_of_io(e: &std::io::Error) -> Errno {
    match e.kind() {
        std::io::ErrorKind::NotFound => Errno::ENOENT,
        std::io::ErrorKind::NotADirectory => Errno::ENOTDIR,
        std::io::ErrorKind::PermissionDenied => Errno::EACCES,
        _ => Errno::EIO,
    }
}

/// Where a link in folder `dir` of disk `on` leads, as a path from that
/// folder. `to`, where it really leads, is on that disk, or on the deepest
/// of the device's `disks` that holds it; `None` when none does.
fn link_within(disks: &[(String, Root)], on: &Root, dir: &str, to: &Path) -> Option<String> {
    let under = |r: &Root| {
        // A mount point may itself be named through a link.
        let mount = std::fs::canonicalize(&r.mount).ok()?;
        Some(to.strip_prefix(mount).ok()?.to_str()?.to_string())
    };
    let up = "../".repeat(dir.split('/').filter(|p| !p.is_empty()).count());
    let path = if let Some(rel) = under(on) {
        format!("{up}{rel}")
    } else {
        let (_, name, rel) = disks
            .iter()
            .filter_map(|(name, r)| Some((r.mount.len(), name, under(r)?)))
            .max_by_key(|(len, ..)| *len)?;
        format!("{up}../{name}/{rel}")
    };
    Some(match path.trim_end_matches('/') {
        "" => ".".to_string(),
        p => p.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(name: &str, mount: &Path) -> (String, Root) {
        let root = Root {
            mount: mount.to_string_lossy().into_owned(),
            name: name.into(),
            fs: String::new(),
            total: 0,
            free: 0,
            removable: false,
            home: false,
        };
        (name.to_string(), root)
    }

    #[test]
    fn a_link_leads_to_its_target_under_disks() {
        let t = tempfile::tempdir().unwrap();
        let top = std::fs::canonicalize(t.path()).unwrap();
        for d in ["home/music", "ssd/songs"] {
            std::fs::create_dir_all(top.join(d)).unwrap();
        }
        let disks = [
            disk("System", &top),
            disk("Home", &top.join("home")),
            disk("SSD", &top.join("ssd")),
        ];
        let from =
            |on: usize, dir: &str, to: &str| link_within(&disks, &disks[on].1, dir, &top.join(to));
        // On the same disk.
        assert_eq!(from(1, "", "home/music").as_deref(), Some("music"));
        assert_eq!(from(1, "a/b", "home/music").as_deref(), Some("../../music"));
        assert_eq!(from(1, "a", "home").as_deref(), Some(".."));
        assert_eq!(from(1, "", "home").as_deref(), Some("."));
        // On another: the deepest that holds it.
        assert_eq!(
            from(1, "music", "ssd/songs").as_deref(),
            Some("../../SSD/songs")
        );
        assert_eq!(from(1, "", "etc").as_deref(), Some("../System/etc"));
        // On none.
        assert_eq!(
            link_within(&disks, &disks[1].1, "", Path::new("/elsewhere")),
            None
        );
    }
}
