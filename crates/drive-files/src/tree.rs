//! A space's file tree: a Loro movable tree of folders and files. Each
//! node's metadata map holds `name`, `kind` (`dir` or `file`), and for
//! files `size`, `mtime` (ms), `hash` (BLAKE3 hex, empty until uploaded)
//! and `mime`, and for a page (a note kept as Loro text, `drive_spine::pages`)
//! `page`, its id. Moves and renames from several devices merge; two files
//! given the same name at once both survive, and listings tell them apart.

use std::collections::{HashMap, HashSet};

use loro::{LoroDoc, LoroMap, LoroTree, LoroValue, TreeID, TreeParentId, ValueOrContainer};

use crate::adopt::{self, Adoption};

/// A folder or a file.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: TreeID,
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub hash: String,
    pub mime: String,
    /// A page's id: its text is in the page's document, not a blob.
    pub page: String,
}

fn tree(doc: &LoroDoc) -> LoroTree {
    let t = doc.get_tree("files");
    if !t.is_fractional_index_enabled() {
        t.enable_fractional_index(0);
    }
    t
}

fn s(m: &LoroMap, k: &str) -> String {
    match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::String(v))) => v.to_string(),
        _ => String::new(),
    }
}

fn n(m: &LoroMap, k: &str) -> i64 {
    match m.get(k) {
        Some(ValueOrContainer::Value(LoroValue::I64(v))) => v,
        Some(ValueOrContainer::Value(LoroValue::Double(v))) => v as i64,
        _ => 0,
    }
}

fn parent_id(parent: Option<TreeID>) -> TreeParentId {
    match parent {
        Some(p) => TreeParentId::Node(p),
        None => TreeParentId::Root,
    }
}

/// One entry, read.
pub fn entry(doc: &LoroDoc, id: TreeID) -> Option<Entry> {
    let t = tree(doc);
    if !t.contains(id) || t.is_node_deleted(&id).unwrap_or(true) {
        return None;
    }
    let m = t.get_meta(id).ok()?;
    Some(Entry {
        id,
        name: s(&m, "name"),
        dir: s(&m, "kind") == "dir",
        size: n(&m, "size").max(0) as u64,
        mtime: n(&m, "mtime"),
        hash: s(&m, "hash"),
        mime: s(&m, "mime"),
        page: s(&m, "page"),
    })
}

/// A folder's entries (`None`: the top), folders first, by name. Two with
/// the same name (made at once on two devices) are told apart: the later
/// becomes `name (2)` in the listing.
pub fn children(doc: &LoroDoc, parent: Option<TreeID>) -> Vec<Entry> {
    let t = tree(doc);
    let ids = t.children(parent_id(parent)).unwrap_or_default();
    let mut out: Vec<Entry> = ids.into_iter().filter_map(|id| entry(doc, id)).collect();
    out.sort_by(|a, b| {
        (!a.dir, a.name.to_lowercase(), a.id.to_string()).cmp(&(
            !b.dir,
            b.name.to_lowercase(),
            b.id.to_string(),
        ))
    });
    tell_apart(&mut out);
    out
}

/// Number the later of the entries sharing a name, past any that already has
/// that number in its own name: every listed name is one entry's alone.
fn tell_apart(entries: &mut [Entry]) {
    let mut count: HashMap<String, u32> = HashMap::new();
    for e in entries.iter() {
        *count.entry(e.name.clone()).or_insert(0) += 1;
    }
    if count.len() == entries.len() {
        return;
    }
    let mut taken: HashSet<String> = count.into_keys().collect();
    let mut seen: HashMap<String, u32> = HashMap::new();
    for e in entries.iter_mut() {
        let k = seen.entry(e.name.clone()).or_insert(0);
        *k += 1;
        if *k == 1 {
            continue;
        }
        while !taken.insert(numbered(&e.name, *k)) {
            *k += 1;
        }
        e.name = numbered(&e.name, *k);
    }
}

/// How many things are in a folder (`None`: the top), not read one by one.
pub fn count(doc: &LoroDoc, parent: Option<TreeID>) -> usize {
    tree(doc).children_num(parent_id(parent)).unwrap_or(0)
}

fn numbered(name: &str, k: u32) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({k}).{ext}"),
        _ => format!("{name} ({k})"),
    }
}

/// The entry with this (listed) name in a folder.
pub fn lookup(doc: &LoroDoc, parent: Option<TreeID>, name: &str) -> Option<Entry> {
    children(doc, parent).into_iter().find(|e| e.name == name)
}

/// The entry at a path (`a/b/c.wav`); `None` for the top.
pub fn resolve(doc: &LoroDoc, path: &str) -> Option<Option<Entry>> {
    let mut cur: Option<Entry> = None;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        let next = lookup(doc, cur.as_ref().map(|e| e.id), part)?;
        cur = Some(next);
    }
    Some(cur)
}

/// An entry's path from the top.
pub fn path_of(doc: &LoroDoc, id: TreeID) -> String {
    let t = tree(doc);
    let mut parts = Vec::new();
    let mut cur = Some(id);
    while let Some(c) = cur {
        if let Some(e) = entry(doc, c) {
            parts.push(e.name);
        }
        cur = match t.parent(c) {
            Some(TreeParentId::Node(p)) => Some(p),
            _ => None,
        };
    }
    parts.reverse();
    parts.join("/")
}

pub fn parent_of(doc: &LoroDoc, id: TreeID) -> Option<TreeID> {
    match tree(doc).parent(id) {
        Some(TreeParentId::Node(p)) => Some(p),
        _ => None,
    }
}

/// A new folder.
pub fn mkdir(doc: &LoroDoc, parent: Option<TreeID>, name: &str) -> loro::LoroResult<TreeID> {
    let t = tree(doc);
    let id = t.create(parent_id(parent))?;
    let m = t.get_meta(id)?;
    m.insert("name", name)?;
    m.insert("kind", "dir")?;
    m.insert("mtime", crate::now_ms())?;
    Ok(id)
}

/// A new file (its bytes not yet uploaded: `hash` empty until they are).
pub fn create_file(doc: &LoroDoc, parent: Option<TreeID>, name: &str) -> loro::LoroResult<TreeID> {
    let t = tree(doc);
    let id = t.create(parent_id(parent))?;
    let m = t.get_meta(id)?;
    m.insert("name", name)?;
    m.insert("kind", "file")?;
    m.insert("size", 0i64)?;
    m.insert("mtime", crate::now_ms())?;
    m.insert("hash", "")?;
    m.insert("mime", mime_of(name))?;
    Ok(id)
}

/// A copy of `e` under `parent` in `doc`, with its name, kind, size, time,
/// hash and type as they are: how a fork of a tree (the node's sandbox)
/// carries entries into a document of its own, sharing the blobs they name
/// and touching the first tree not at all. A page keeps no text here.
pub fn copy_entry(doc: &LoroDoc, parent: Option<TreeID>, e: &Entry) -> loro::LoroResult<TreeID> {
    let t = tree(doc);
    let id = t.create(parent_id(parent))?;
    let m = t.get_meta(id)?;
    m.insert("name", e.name.as_str())?;
    m.insert("kind", if e.dir { "dir" } else { "file" })?;
    m.insert("mtime", e.mtime)?;
    if !e.dir {
        m.insert("size", e.size as i64)?;
        m.insert("hash", e.hash.as_str())?;
        m.insert("mime", e.mime.as_str())?;
    }
    Ok(id)
}

/// A page in the tree: a Markdown file whose text is the page document
/// `page` (`drive_spine::pages`), edited live rather than uploaded.
pub fn create_page(
    doc: &LoroDoc,
    parent: Option<TreeID>,
    name: &str,
    page: &str,
) -> loro::LoroResult<TreeID> {
    let id = create_file(doc, parent, name)?;
    let m = tree(doc).get_meta(id)?;
    m.insert("page", page)?;
    m.insert("mime", "text/markdown")?;
    Ok(id)
}

/// A file's new content: its size and hash (the commit point of an upload).
/// Over a version somebody else may have replaced meanwhile it is saved with
/// [`crate::conflicts::save`], which loses neither.
pub fn set_content(doc: &LoroDoc, id: TreeID, size: u64, hash: &str) -> loro::LoroResult<()> {
    set_content_at(doc, id, size, hash, crate::now_ms())
}

/// [`set_content`], modified at `mtime` (ms).
pub(crate) fn set_content_at(
    doc: &LoroDoc,
    id: TreeID,
    size: u64,
    hash: &str,
    mtime: i64,
) -> loro::LoroResult<()> {
    let m = tree(doc).get_meta(id)?;
    // Written even when it is the same (the document skips a value that is
    // there already): of two saves made apart, one wins both its size and
    // its hash, never one of each.
    let size = size as i64;
    if m.get("size").is_some() && n(&m, "size") == size {
        m.delete("size")?;
    }
    m.insert("size", size)?;
    m.insert("hash", hash)?;
    m.insert("mtime", mtime)?;
    Ok(())
}

/// An entry's metadata.
pub(crate) fn meta(doc: &LoroDoc, id: TreeID) -> loro::LoroResult<LoroMap> {
    tree(doc).get_meta(id)
}

/// `name.ext`, else `name (2).ext`, …: the first that is not `taken`.
pub fn unused_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    let mut free = name.to_string();
    let mut n = 2;
    while taken(&free) {
        free = format!("{stem} ({n}){ext}");
        n += 1;
    }
    free
}

/// Move and/or rename.
pub fn rename(
    doc: &LoroDoc,
    id: TreeID,
    parent: Option<TreeID>,
    name: &str,
) -> loro::LoroResult<()> {
    let t = tree(doc);
    if t.parent(id) != Some(parent_id(parent)) {
        t.mov(id, parent_id(parent))?;
    }
    let m = t.get_meta(id)?;
    m.insert("name", name)?;
    m.insert("mime", mime_of(name))?;
    Ok(())
}

/// The folder at the top where removed things go.
pub const TRASH: &str = "Trash";

/// Remove an entry: move it (and everything under it) into the Trash
/// folder at the top, renamed if the Trash already holds that name.
/// Nothing in the tree is ever deleted, so every file's bytes stay
/// reachable. `false`: refused, because it is the Trash itself or already
/// in it (emptying the Trash is not something Drive does).
pub fn trash(doc: &LoroDoc, id: TreeID) -> loro::LoroResult<bool> {
    let bin = match lookup(doc, None, TRASH) {
        Some(e) if e.dir => e.id,
        _ => mkdir(doc, None, TRASH)?,
    };
    if id == bin || in_trash(doc, id) {
        return Ok(false);
    }
    let name = entry(doc, id).map(|e| e.name).unwrap_or_default();
    let mut put = name.clone();
    let mut n = 2;
    while lookup(doc, Some(bin), &put).is_some_and(|e| e.id != id) {
        put = format!("{name} ({n})");
        n += 1;
    }
    crate::rescue::note(doc, id, &name)?;
    rename(doc, id, Some(bin), &put)?;
    tree(doc).get_meta(id)?.insert("trashed", crate::now_ms())?;
    Ok(true)
}

/// Where an entry was before it went into the Trash.
#[derive(Clone, Debug, PartialEq)]
pub struct Trashed {
    pub id: TreeID,
    parent: Option<TreeID>,
    name: String,
    /// A page's is not what its name says, and a folder has none.
    mime: String,
}

/// The ones of `ids` that can go into the Trash: not the Trash itself, and
/// nothing that is in it.
pub fn trashable(doc: &LoroDoc, ids: &[TreeID]) -> Vec<TreeID> {
    // A folder's entries are in the Trash together or not at all.
    let mut gone: HashMap<TreeID, bool> = HashMap::new();
    ids.iter()
        .copied()
        .filter(|&id| match parent_of(doc, id) {
            Some(p) => !*gone.entry(p).or_insert_with(|| in_trash(doc, p)),
            None => !in_trash(doc, id),
        })
        .collect()
}

/// [`trash`] for many at once: the names in the Trash are read once,
/// however many go in. The Trash itself, and what is in it already (or
/// went with its folder), are left as they are. Returns what [`untrash`]
/// puts back.
pub fn trash_all(doc: &LoroDoc, ids: &[TreeID]) -> loro::LoroResult<Vec<Trashed>> {
    let bin = match lookup(doc, None, TRASH) {
        Some(e) if e.dir => e.id,
        _ => mkdir(doc, None, TRASH)?,
    };
    let mut taken: HashSet<String> = children(doc, Some(bin))
        .into_iter()
        .map(|e| e.name)
        .collect();
    // The number the next one of a name gets.
    let mut next: HashMap<String, u32> = HashMap::new();
    let mut gone = Vec::new();
    for &id in ids {
        let Some(e) = entry(doc, id).filter(|_| !in_trash(doc, id)) else {
            continue;
        };
        let mut put = e.name.clone();
        while taken.contains(&put) {
            let n = next.entry(e.name.clone()).or_insert(2);
            put = format!("{} ({n})", e.name);
            *n += 1;
        }
        gone.push(Trashed {
            id,
            parent: parent_of(doc, id),
            name: e.name,
            mime: e.mime,
        });
        crate::rescue::note(doc, id, &gone[gone.len() - 1].name)?;
        rename(doc, id, Some(bin), &put)?;
        tree(doc).get_meta(id)?.insert("trashed", crate::now_ms())?;
        taken.insert(put);
    }
    Ok(gone)
}

/// Put back what [`trash_all`] took: every entry where it was, as it was.
/// What has left the Trash since stays where it is now, and one that cannot
/// go back keeps none of the others from it.
pub fn untrash(doc: &LoroDoc, gone: &[Trashed]) -> loro::LoroResult<()> {
    let mut done = Ok(());
    // The last one first: a file that went before its folder finds the
    // folder back.
    for t in gone.iter().rev() {
        done = done.and(put_back(doc, t));
    }
    done
}

fn put_back(doc: &LoroDoc, t: &Trashed) -> loro::LoroResult<()> {
    if entry(doc, t.id).is_none() || !in_trash(doc, t.id) {
        return Ok(());
    }
    // Its folder can have been thrown away since.
    let folder = crate::rescue::home_for(doc, t.parent)?;
    rename(doc, t.id, folder, &t.name)?;
    let m = tree(doc).get_meta(t.id)?;
    if t.mime.is_empty() {
        m.delete("mime")?;
    } else {
        m.insert("mime", t.mime.as_str())?;
    }
    if m.get("trashed").is_some() {
        m.delete("trashed")?;
    }
    Ok(())
}

/// Where an entry was before it was moved to another folder.
#[derive(Clone, Debug, PartialEq)]
pub struct Moved {
    pub id: TreeID,
    from: Option<TreeID>,
    to: Option<TreeID>,
    was: String,
}

/// Whether `id` is `folder` or somewhere inside it.
pub fn is_within(doc: &LoroDoc, id: TreeID, folder: TreeID) -> bool {
    let mut at = Some(id);
    while let Some(cur) = at {
        if cur == folder {
            return true;
        }
        at = parent_of(doc, cur);
    }
    false
}

/// Move entries into a folder (`None`: the top). One whose name is taken
/// there, by a folder kept on a computer (`adoptions`) too, gets a number. Left where they are: what is there already, what
/// comes along inside another of them, a folder that would go into itself,
/// and what is in the Trash. Returns what [`move_back`] undoes.
pub fn move_all(
    doc: &LoroDoc,
    ids: &[TreeID],
    to: Option<TreeID>,
    adoptions: &[Adoption],
) -> loro::LoroResult<Vec<Moved>> {
    if to.is_some_and(|f| in_trash(doc, f) || !entry(doc, f).is_some_and(|e| e.dir)) {
        return Ok(Vec::new());
    }
    let all: HashSet<TreeID> = ids.iter().copied().collect();
    let along = |id: TreeID| {
        let mut at = parent_of(doc, id);
        while let Some(cur) = at {
            if all.contains(&cur) {
                return true;
            }
            at = parent_of(doc, cur);
        }
        false
    };
    let going: Vec<(TreeID, Entry)> = ids
        .iter()
        .filter(|&&id| parent_of(doc, id) != to && !in_trash(doc, id) && !along(id))
        .filter(|&&id| !to.is_some_and(|f| is_within(doc, f, id)))
        .filter_map(|&id| Some((id, entry(doc, id)?)))
        .collect();
    let mut taken = names_in(doc, to, adoptions);
    let mut moved = Vec::new();
    for (id, e) in going {
        let from = parent_of(doc, id);
        put_in(doc, id, to, &e, &mut taken)?;
        moved.push(Moved {
            id,
            from,
            to,
            was: e.name,
        });
    }
    Ok(moved)
}

/// Every one back where it was, under the name it had. What went on to
/// somewhere else since stays there.
pub fn move_back(doc: &LoroDoc, moved: &[Moved], adoptions: &[Adoption]) -> loro::LoroResult<()> {
    let mut done = Ok(());
    for m in moved.iter().rev() {
        let Some(e) = entry(doc, m.id).filter(|_| parent_of(doc, m.id) == m.to) else {
            continue;
        };
        let back = crate::rescue::home_for(doc, m.from).and_then(|folder| {
            let was = Entry {
                name: m.was.clone(),
                ..e
            };
            put_in(
                doc,
                m.id,
                folder,
                &was,
                &mut names_in(doc, folder, adoptions),
            )
        });
        done = done.and(back);
    }
    done
}

/// The names nothing new in a folder can have. At the top the Trash's is
/// kept for the Trash, there yet or not. A folder kept on a computer is
/// shown at its place, and what has its name in the tree is not.
fn names_in(doc: &LoroDoc, folder: Option<TreeID>, adoptions: &[Adoption]) -> HashSet<String> {
    let at = folder.map(|f| path_of(doc, f)).unwrap_or_default();
    let kept = adopt::names_in(adoptions, &at).into_iter().map(|(n, _)| n);
    let own = children(doc, folder).into_iter().map(|e| e.name);
    let mut names: HashSet<String> = own.chain(kept).collect();
    if folder.is_none() {
        names.insert(TRASH.to_string());
    }
    names
}

/// Move `e` into a folder where `taken` are the names. What kind of file it
/// is does not change with where it is.
fn put_in(
    doc: &LoroDoc,
    id: TreeID,
    folder: Option<TreeID>,
    e: &Entry,
    taken: &mut HashSet<String>,
) -> loro::LoroResult<()> {
    let name = if e.dir {
        let mut names = (2..).map(|n| format!("{} ({n})", e.name));
        std::iter::once(e.name.clone())
            .chain(&mut names)
            .find(|n| !taken.contains(n))
            .unwrap_or_default()
    } else {
        unused_name(&e.name, |n| taken.contains(n))
    };
    let t = tree(doc);
    t.mov(id, parent_id(folder))?;
    t.get_meta(id)?.insert("name", name.as_str())?;
    taken.insert(name);
    Ok(())
}

/// Whether an entry is the Trash or inside it.
pub fn in_trash(doc: &LoroDoc, id: TreeID) -> bool {
    let mut at = Some(id);
    while let Some(cur) = at {
        if parent_of(doc, cur).is_none()
            && entry(doc, cur).is_some_and(|e| e.dir && e.name == TRASH)
        {
            return true;
        }
        at = parent_of(doc, cur);
    }
    false
}

/// Every file, with its path.
pub fn files(doc: &LoroDoc) -> Vec<(String, Entry)> {
    let mut out = Vec::new();
    let mut stack: Vec<(Option<TreeID>, String)> = vec![(None, String::new())];
    while let Some((p, prefix)) = stack.pop() {
        for e in children(doc, p) {
            let path = if prefix.is_empty() {
                e.name.clone()
            } else {
                format!("{prefix}/{}", e.name)
            };
            if e.dir {
                stack.push((Some(e.id), path));
            } else {
                out.push((path, e));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Every file at or under a path, with its path from the top: the file
/// itself when the path names one, every file below when it names a
/// folder (`""`: the top, the Trash left out), nothing when it names
/// nothing. Like [`files`], sorted by path.
pub fn files_under(doc: &LoroDoc, path: &str) -> Vec<(String, Entry)> {
    let path = path
        .split('/')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("/");
    let start = match resolve(doc, &path) {
        None => return Vec::new(),
        Some(Some(e)) if !e.dir => return vec![(path, e)],
        Some(start) => start.map(|e| e.id),
    };
    let mut out = Vec::new();
    let mut stack = vec![(start, path)];
    while let Some((p, prefix)) = stack.pop() {
        for e in children(doc, p) {
            if p.is_none() && e.dir && e.name == TRASH {
                continue;
            }
            let path = if prefix.is_empty() {
                e.name.clone()
            } else {
                format!("{prefix}/{}", e.name)
            };
            if e.dir {
                stack.push((Some(e.id), path));
            } else {
                out.push((path, e));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// A tree id as text, and back (for links and the file browser).
pub fn id_string(id: TreeID) -> String {
    id.to_string()
}

pub fn parse_id(s: &str) -> Option<TreeID> {
    TreeID::try_from(s).ok()
}

/// A MIME type from a file name.
pub fn mime_of(name: &str) -> &'static str {
    match name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("wav") => "audio/wav",
        Some("mp3") => "audio/mpeg",
        Some("flac") => "audio/flac",
        Some("aif" | "aiff") => "audio/aiff",
        Some("m4a") => "audio/mp4",
        Some("ogg" | "oga") => "audio/ogg",
        Some("opus") => "audio/opus",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("avif") => "image/avif",
        Some("svg") => "image/svg+xml",
        Some("pdf") => "application/pdf",
        Some("txt" | "md" | "csv" | "log") => "text/plain",
        Some("json") => "application/json",
        Some("mp4" | "m4v") => "video/mp4",
        Some("mov") => "video/quicktime",
        Some("webm") => "video/webm",
        Some("html" | "htm") => "text/html",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_move_to_a_folder_and_back() {
        let a = LoroDoc::new();
        let songs = mkdir(&a, None, "Songs v1.2").unwrap();
        let takes = mkdir(&a, Some(songs), "Takes").unwrap();
        let one = create_file(&a, Some(takes), "one.wav").unwrap();
        let old = mkdir(&a, None, "Old").unwrap();
        let there = create_file(&a, Some(old), "one.wav").unwrap();
        let page = create_page(&a, Some(songs), "Words", "x:1").unwrap();
        a.commit();
        let before: Vec<String> = [songs, takes, one, there, page]
            .map(|id| path_of(&a, id))
            .to_vec();
        let mime = entry(&a, page).unwrap().mime;

        // Into itself, or into something inside it: nothing happens.
        assert!(move_all(&a, &[songs], Some(songs), &[]).unwrap().is_empty());
        assert!(move_all(&a, &[songs], Some(takes), &[]).unwrap().is_empty());
        // Where it is already.
        assert!(move_all(&a, &[one], Some(takes), &[]).unwrap().is_empty());

        // What is inside a folder that goes comes along in it.
        let gone = move_all(&a, &[one, takes, page], Some(old), &[]).unwrap();
        assert_eq!(gone.len(), 2);
        assert_eq!(path_of(&a, one), "Old/Takes/one.wav");
        assert_eq!(path_of(&a, page), "Old/Words");
        assert_eq!(entry(&a, page).unwrap().mime, mime);

        // A name that is taken gets a number, and loses it again.
        let more = move_all(&a, &[one], Some(old), &[]).unwrap();
        assert_eq!(path_of(&a, one), "Old/one (2).wav");
        move_back(&a, &more, &[]).unwrap();
        move_back(&a, &gone, &[]).unwrap();
        let after: Vec<String> = [songs, takes, one, there, page]
            .map(|id| path_of(&a, id))
            .to_vec();
        assert_eq!(after, before);
    }

    #[test]
    fn a_move_never_goes_into_the_trash_or_takes_its_name() {
        let a = LoroDoc::new();
        let odd = mkdir(&a, None, "Odd").unwrap();
        let named = mkdir(&a, Some(odd), TRASH).unwrap();
        let old = create_file(&a, None, "old.txt").unwrap();
        move_all(&a, &[named], None, &[]).unwrap();
        assert_eq!(path_of(&a, named), "Trash (2)");
        trash(&a, old).unwrap();
        let bin = lookup(&a, None, TRASH).unwrap().id;
        assert!(move_all(&a, &[odd], Some(bin), &[]).unwrap().is_empty());
        assert!(move_all(&a, &[old], Some(odd), &[]).unwrap().is_empty());
    }

    /// A folder kept on a computer is shown at its place: nothing else
    /// there gets its name, moved in or put back.
    #[test]
    fn a_move_does_not_hide_behind_a_folder_kept_on_a_computer() {
        let kept = |at: &str| Adoption {
            at: at.into(),
            location: "l1".into(),
            sub: String::new(),
            by: "d1".into(),
            added: 1,
        };
        let a = LoroDoc::new();
        let studio = mkdir(&a, None, "Studio").unwrap();
        let archive = mkdir(&a, None, "Archive").unwrap();
        let file = create_file(&a, None, "Tapes").unwrap();
        let kept_there = [kept("Studio/Archive"), kept("Studio/Tapes/1998")];
        let moved = move_all(&a, &[archive, file], Some(studio), &kept_there).unwrap();
        assert_eq!(path_of(&a, archive), "Studio/Archive (2)");
        assert_eq!(path_of(&a, file), "Studio/Tapes (2)");
        move_back(&a, &moved, &kept_there).unwrap();
        assert_eq!(path_of(&a, archive), "Archive");
        assert_eq!(path_of(&a, file), "Tapes");

        // One kept meanwhile where it came from.
        let moved = move_all(&a, &[archive], Some(studio), &[]).unwrap();
        assert_eq!(path_of(&a, archive), "Studio/Archive");
        move_back(&a, &moved, &[kept("Archive")]).unwrap();
        assert_eq!(path_of(&a, archive), "Archive (2)");
    }

    #[test]
    fn a_move_undone_leaves_what_somebody_moved_on() {
        let a = LoroDoc::new();
        let (x, y) = (mkdir(&a, None, "X").unwrap(), mkdir(&a, None, "Y").unwrap());
        let f = create_file(&a, None, "f.txt").unwrap();
        let moved = move_all(&a, &[f], Some(x), &[]).unwrap();
        move_all(&a, &[f], Some(y), &[]).unwrap();
        move_back(&a, &moved, &[]).unwrap();
        assert_eq!(path_of(&a, f), "Y/f.txt");
    }

    #[test]
    fn files_under_a_folder_a_file_or_the_top() {
        let a = LoroDoc::new();
        let studio = mkdir(&a, None, "Studio").unwrap();
        let songs = mkdir(&a, Some(studio), "Songs").unwrap();
        let song = mkdir(&a, Some(songs), "Know Me").unwrap();
        let chart = create_file(&a, Some(song), "chart.kf").unwrap();
        set_content(&a, chart, 3, &"c".repeat(64)).unwrap();
        let sets = mkdir(&a, Some(studio), "Setlists").unwrap();
        let set = create_file(&a, Some(sets), "sunday.setlist").unwrap();
        set_content(&a, set, 5, &"s".repeat(64)).unwrap();
        let old = create_file(&a, None, "old.txt").unwrap();
        trash(&a, old).unwrap();
        a.commit();
        let paths =
            |p: &str| -> Vec<String> { files_under(&a, p).into_iter().map(|(p, _)| p).collect() };
        assert_eq!(
            paths("Studio/Songs/Know Me"),
            ["Studio/Songs/Know Me/chart.kf"]
        );
        assert_eq!(paths("/Studio/Songs/"), ["Studio/Songs/Know Me/chart.kf"]);
        assert_eq!(
            paths("Studio/Setlists/sunday.setlist"),
            ["Studio/Setlists/sunday.setlist"]
        );
        assert_eq!(
            paths(""),
            [
                "Studio/Setlists/sunday.setlist",
                "Studio/Songs/Know Me/chart.kf"
            ],
            "the Trash is left out"
        );
        assert!(paths("Studio/Nope").is_empty());
    }

    #[test]
    fn many_go_to_the_trash_at_once_and_come_back() {
        let d = LoroDoc::new();
        let songs = mkdir(&d, None, "Songs").unwrap();
        let kick = create_file(&d, Some(songs), "kick.wav").unwrap();
        let other = mkdir(&d, None, "Other").unwrap();
        let kick2 = create_file(&d, Some(other), "kick.wav").unwrap();
        let old = create_file(&d, None, "kick.wav").unwrap();
        trash(&d, old).unwrap();
        let bin = resolve(&d, "Trash").unwrap().unwrap().id;

        // A file, then its own folder, a name taken twice over, and what
        // the Trash does not take: itself and what is in it.
        let gone = trash_all(&d, &[kick2, kick, other, bin, old]).unwrap();
        d.commit();
        let ids: Vec<TreeID> = gone.iter().map(|t| t.id).collect();
        assert_eq!(ids, [kick2, kick, other]);
        assert_eq!(path_of(&d, kick2), "Trash/kick.wav (2)");
        assert_eq!(path_of(&d, kick), "Trash/kick.wav (3)");
        assert_eq!(path_of(&d, other), "Trash/Other");
        assert!(trash_all(&d, &[kick, other]).unwrap().is_empty());
        assert_eq!(trashable(&d, &[songs, bin, kick, old]), [songs]);

        untrash(&d, &gone).unwrap();
        d.commit();
        assert_eq!(path_of(&d, kick), "Songs/kick.wav");
        assert_eq!(path_of(&d, kick2), "Other/kick.wav");
        assert_eq!(path_of(&d, old), "Trash/kick.wav");
        // Back for good: it can go again.
        assert_eq!(trash_all(&d, &[kick]).unwrap().len(), 1);
    }

    #[test]
    fn a_folder_takes_what_is_in_it_to_the_trash() {
        let d = LoroDoc::new();
        let songs = mkdir(&d, None, "Songs").unwrap();
        let kick = create_file(&d, Some(songs), "kick.wav").unwrap();
        let gone = trash_all(&d, &[songs, kick]).unwrap();
        assert_eq!(gone.len(), 1);
        assert_eq!(path_of(&d, kick), "Trash/Songs/kick.wav");
        assert!(trashable(&d, &[kick]).is_empty());
    }

    #[test]
    fn what_comes_back_from_the_trash_is_as_it_was() {
        let d = LoroDoc::new();
        let songs = mkdir(&d, None, "Songs").unwrap();
        let words = create_page(&d, Some(songs), "Words v1.2", "page1").unwrap();
        let kick = create_file(&d, Some(songs), "kick.wav").unwrap();
        d.commit();
        let all = |d: &LoroDoc| [songs, words, kick].map(|id| (path_of(d, id), entry(d, id)));
        let before = all(&d);
        assert_eq!(entry(&d, words).unwrap().mime, "text/markdown");

        let gone = trash_all(&d, &[words, kick, songs]).unwrap();
        d.commit();
        untrash(&d, &gone).unwrap();
        d.commit();
        assert_eq!(all(&d), before);
        let meta = tree(&d).get_meta(songs).unwrap();
        assert!(meta.get("mime").is_none() && meta.get("trashed").is_none());
    }

    #[test]
    fn an_undo_leaves_what_has_left_the_trash_since() {
        let d = LoroDoc::new();
        let songs = mkdir(&d, None, "Songs").unwrap();
        let kick = create_file(&d, Some(songs), "kick.wav").unwrap();
        let snare = create_file(&d, Some(songs), "snare.wav").unwrap();
        let gone = trash_all(&d, &[kick, snare]).unwrap();
        // Somebody else fetched one out of the Trash, to another place.
        rename(&d, kick, None, "kick in.wav").unwrap();
        untrash(&d, &gone).unwrap();
        assert_eq!(path_of(&d, kick), "kick in.wav");
        assert_eq!(path_of(&d, snare), "Songs/snare.wav");
    }

    #[test]
    fn an_undo_into_a_folder_thrown_away_since_is_in_sight() {
        let d = LoroDoc::new();
        let songs = mkdir(&d, None, "Songs").unwrap();
        let kick = create_file(&d, Some(songs), "kick.wav").unwrap();
        let gone = trash_all(&d, &[kick]).unwrap();
        trash(&d, songs).unwrap();
        untrash(&d, &gone).unwrap();
        assert_eq!(path_of(&d, kick), "Songs/kick.wav");
        assert!(in_trash(&d, songs));
    }

    #[test]
    fn folders_files_paths_and_clashes() {
        let a = LoroDoc::new();
        let stems = mkdir(&a, None, "Stems").unwrap();
        let kick = create_file(&a, Some(stems), "kick.wav").unwrap();
        set_content(&a, kick, 12, &"a".repeat(64)).unwrap();
        a.commit();
        assert_eq!(path_of(&a, kick), "Stems/kick.wav");
        assert_eq!(resolve(&a, "Stems/kick.wav").unwrap().unwrap().size, 12);
        assert_eq!(files(&a).len(), 1);
        assert_eq!((count(&a, None), count(&a, Some(stems))), (1, 1));

        // Two devices make "notes.txt" at once: both survive, told apart.
        let b = LoroDoc::new();
        b.import(&a.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        create_file(&a, None, "notes.txt").unwrap();
        create_file(&b, None, "notes.txt").unwrap();
        a.commit();
        b.commit();
        a.import(&b.export(loro::ExportMode::Snapshot).unwrap())
            .unwrap();
        let names: Vec<String> = children(&a, None).into_iter().map(|e| e.name).collect();
        assert_eq!(names, ["Stems", "notes.txt", "notes (2).txt"]);

        // One already called that keeps its name, and nobody else gets it.
        let two = create_file(&a, None, "notes (2).txt").unwrap();
        let names: HashSet<String> = children(&a, None).into_iter().map(|e| e.name).collect();
        assert_eq!(names.len(), 4, "{names:?}");
        assert_eq!(lookup(&a, None, "notes (2).txt").unwrap().id, two);
        assert!(names.contains("notes (3).txt"), "{names:?}");

        // Rename and move.
        rename(&a, kick, None, "Kick In.wav").unwrap();
        assert!(resolve(&a, "Kick In.wav").unwrap().is_some());
        assert!(children(&a, Some(stems)).is_empty());
        assert_eq!(count(&a, Some(stems)), 0, "what moved out is not counted");
        // Removing moves into the Trash; nothing is deleted.
        assert!(trash(&a, stems).unwrap());
        assert!(resolve(&a, "Stems").is_none());
        assert!(resolve(&a, "Trash/Stems").unwrap().is_some());
        assert!(in_trash(&a, stems));
        // Removing from the Trash (or the Trash itself) is refused.
        assert!(!trash(&a, stems).unwrap());
        let bin = resolve(&a, "Trash").unwrap().unwrap().id;
        assert!(!trash(&a, bin).unwrap());
        // A second "Stems" goes in beside the first.
        let again = mkdir(&a, None, "Stems").unwrap();
        assert!(trash(&a, again).unwrap());
        assert!(resolve(&a, "Trash/Stems (2)").unwrap().is_some());
        // A trashed file keeps its bytes.
        let gone = create_file(&a, None, "mix.wav").unwrap();
        set_content(&a, gone, 9, &"b".repeat(64)).unwrap();
        assert!(trash(&a, gone).unwrap());
        assert_eq!(
            resolve(&a, "Trash/mix.wav").unwrap().unwrap().hash,
            "b".repeat(64)
        );
    }
}
