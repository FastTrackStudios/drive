//! What Drive knows an opened file as (drive#275): its name, its id and
//! place in the Drive tree, and the key its tags and comments are under.

use std::path::Path;

use drive_files::{adopt, space, tree, working};
use drive_local::LocalFile;

use super::Apps;
use super::peer::Ask;
use super::resolve::Source;

/// `path`'s part under `base`, when it is under it.
fn under<'a>(path: &'a str, base: &str) -> Option<&'a str> {
    if base.is_empty() {
        return Some(path);
    }
    let rest = path.strip_prefix(base)?;
    if rest.is_empty() {
        return Some("");
    }
    rest.strip_prefix('/')
}

fn base_name(path: &str) -> &str {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
}

impl Apps {
    /// The tree file a location's file is: the one a working copy (this
    /// device's or another's) keeps there.
    pub(crate) fn tree_entry_at(&self, location: &str, path: &str) -> Option<tree::Entry> {
        working::working_copies(&self.a.space)
            .into_iter()
            .filter(|w| w.location == location)
            .find_map(|w| {
                let rel = under(path, w.sub.trim_matches('/'))?;
                let root = tree::parse_id(&w.root)?;
                tree::entry(&self.a.files, root)?;
                if tree::in_trash(&self.a.files, root) {
                    return None;
                }
                let at = adopt::join(&tree::path_of(&self.a.files, root), rel);
                tree::resolve(&self.a.files, &at).flatten()
            })
    }

    /// The location of this device a path on its disk is in, and the path
    /// under it (the deepest one, when they nest).
    pub(crate) fn location_of(&self, file: &Path) -> Option<(space::Location, String)> {
        self.a
            .my_locations()
            .into_iter()
            .filter(|l| l.storage.is_empty())
            .filter_map(|l| {
                let root = std::fs::canonicalize(&l.path).unwrap_or_else(|_| l.path.clone().into());
                let rel = file
                    .strip_prefix(&l.path)
                    .or_else(|_| file.strip_prefix(&root))
                    .ok()?
                    .to_string_lossy()
                    .into_owned();
                Some((l, rel))
            })
            .max_by_key(|(l, _)| l.path.len())
    }

    fn name_as_in_tree(&self, f: &mut LocalFile, e: &tree::Entry) {
        let id = tree::id_string(e.id);
        f.name = e.name.clone();
        f.drive_path = Some(tree::path_of(&self.a.files, e.id));
        f.key = Some(format!("file:{id}"));
        f.id = Some(id);
    }

    /// Fill in what Drive knows `f` as, opened as `target`. `look`: the
    /// file may be read a little for its key (its sampled hash) when no
    /// index has it; without it such a file has no key.
    pub(crate) async fn name_it(&self, target: &str, src: &Source, f: &mut LocalFile, look: bool) {
        let t = target.trim();
        // (A content has no name of its own.)
        if !t.starts_with("content:") {
            f.name = base_name(t.split_once(':').map_or(t, |(_, p)| p)).to_string();
        }
        // Named by its place or id in the tree.
        let entry = if let Some(path) = t.strip_prefix("drive:") {
            tree::resolve(&self.a.files, path.trim_matches('/')).flatten()
        } else if let Some(id) = t.strip_prefix("file:") {
            tree::parse_id(id).and_then(|id| tree::entry(&self.a.files, id))
        } else {
            None
        };
        if let Some(e) = entry.filter(|e| !e.dir) {
            return self.name_as_in_tree(f, &e);
        }
        // A file of a location, here or on another computer.
        let place = match src {
            Source::Local { path, .. } => {
                f.name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.location_of(path).map(|(l, rel)| (l.id, rel))
            }
            Source::Remote {
                ask: Ask::ProvideLocation { location, path },
                ..
            } => Some((location.clone(), path.clone())),
            _ => None,
        };
        if let Some((location, path)) = &place {
            f.name = base_name(path).to_string();
            if let Some(e) = self.tree_entry_at(location, path) {
                return self.name_as_in_tree(f, &e);
            }
            f.drive_path = adopt::logical_of(&self.a.adoptions(), location, path);
            if let Some(e) = self.a.index_entry(location, path).await
                && !e.sampled.is_empty()
                && e.size == f.size
            {
                f.key = Some(format!("content:{}", e.sampled));
                return;
            }
        }
        if !look {
            return;
        }
        let path = f.path.clone();
        let sampled = tokio::task::spawn_blocking(move || drive_files::hash::sampled(&path)).await;
        if let Ok(Ok(h)) = sampled {
            f.key = Some(format!("content:{h}"));
        }
    }
}
