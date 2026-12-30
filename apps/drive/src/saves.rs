//! What the app puts in a Drive tree: a new version of a file (the viewer's
//! edits) and new files (uploads). Neither takes the place of something
//! somebody else put there.

use std::collections::HashMap;

use drive_files::conflicts::{self, Content, Saver};
use drive_files::tree;
use loro::{LoroDoc, LoroResult, TreeID};

const DEVICE: &str = "drive.saver";

/// An edit of a file on its way: what was typed, until the Drive has it. It
/// is the app's, not the preview's it was made in: closing that, or looking
/// at the next file, takes nothing away.
#[derive(Clone, Debug, PartialEq)]
pub struct Edit {
    pub space: String,
    /// The file (its entry in the tree) and its name.
    pub file: String,
    pub name: String,
    pub bytes: Vec<u8>,
    /// The version it was made from.
    pub base: String,
}

/// The edits on their way, the oldest first, one file's one after another.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Edits {
    waiting: Vec<Edit>,
    /// Files whose first edit is being sent now.
    going: Vec<String>,
    /// Files whose last try failed, and why.
    failed: HashMap<String, String>,
}

impl Edits {
    /// One more. Whether to start sending this file's.
    pub fn add(&mut self, e: Edit) -> bool {
        let file = e.file.clone();
        self.waiting.push(e);
        self.start(&file)
    }

    /// Start sending `file`'s edits (again), if none is on its way.
    pub fn start(&mut self, file: &str) -> bool {
        self.failed.remove(file);
        let any = self.waiting.iter().any(|e| e.file == file);
        let start = any && !self.going.iter().any(|f| f == file);
        if start {
            self.going.push(file.to_string());
        }
        start
    }

    /// The one to send now.
    pub fn first(&self, file: &str) -> Option<Edit> {
        self.waiting.iter().find(|e| e.file == file).cloned()
    }

    /// The first one of `file` is in the Drive.
    pub fn sent(&mut self, file: &str) {
        if let Some(at) = self.waiting.iter().position(|e| e.file == file) {
            self.waiting.remove(at);
        }
        if self.first(file).is_none() {
            self.going.retain(|f| f != file);
        }
    }

    /// The first one of `file` did not go. When the next one was made from
    /// it, that one is enough: it is as if it had been made from what the
    /// first was made from. (One made from another version, the file opened
    /// anew meanwhile, has none of the first's words: both stay.) True when
    /// there is one to send instead.
    pub fn refused(&mut self, file: &str, why: String) -> bool {
        let mut own = self.waiting.iter_mut().filter(|e| e.file == file);
        if let (Some(first), Some(second)) = (own.next(), own.next())
            && second.base == drive_files::hash::of_bytes(&first.bytes)
        {
            second.base = std::mem::take(&mut first.base);
            if let Some(at) = self.waiting.iter().position(|e| e.file == file) {
                self.waiting.remove(at);
            }
            return true;
        }
        self.going.retain(|f| f != file);
        self.failed.insert(file.to_string(), why);
        false
    }

    /// Whether there is anything the Drive does not have yet.
    pub fn any(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// What to say about `file`: nothing on its way, sending, or why not.
    #[cfg_attr(feature = "mobile", allow(dead_code))] // (No editors on a phone.)
    pub fn state(&self, file: &str) -> Option<Result<(), String>> {
        if let Some(why) = self.failed.get(file) {
            return Some(Err(why.clone()));
        }
        self.going.iter().any(|f| f == file).then_some(Ok(()))
    }

    /// The files whose edits did not go: (space, file, name).
    pub fn not_saved(&self) -> Vec<(String, String, String)> {
        let mut out: Vec<(String, String, String)> = Vec::new();
        for e in &self.waiting {
            if self.failed.contains_key(&e.file) && !out.iter().any(|(_, f, _)| *f == e.file) {
                out.push((e.space.clone(), e.file.clone(), e.name.clone()));
            }
        }
        out
    }
}

/// This tab's id in the notes about who saved what: another tab is another
/// document, whose saves are its own.
pub fn writer(doc: &LoroDoc) -> String {
    conflicts::writer(&device(), doc)
}

/// This browser's id in the notes about who saved what: its own for good,
/// not a name anybody sees.
pub fn device() -> String {
    if let Some(id) = drive_dioxus::env::get(DEVICE).filter(|id| !id.is_empty()) {
        return id;
    }
    let random = drive_dioxus::env::random_hex32();
    let id = format!("{}{}", conflicts::BROWSER, &random[..random.len().min(16)]);
    drive_dioxus::env::set(DEVICE, &id);
    id
}

/// The devices' names, for a version kept beside a file.
pub fn names(registry: &LoroDoc) -> HashMap<String, String> {
    conflicts::device_names(registry)
}

/// A new version of file `id`, made from the version `base` that was open
/// here (its hash). A newer one that arrived meanwhile is kept beside it.
pub fn new_version(
    doc: &LoroDoc,
    id: TreeID,
    new: Content<'_>,
    base: &str,
    device: &str,
    names: &HashMap<String, String>,
) -> LoroResult<()> {
    // (Thrown away elsewhere while it was open here: it is worked on.)
    if tree::in_trash(doc, id) {
        drive_files::rescue::put_back(doc, &[id])?;
    }
    let by = Saver { device, names };
    conflicts::save(doc, id, new, Some(base), by).map(|_| ())
}

/// An uploaded file in `folder`. When its name is taken by anything but the
/// same file it gets a number: what is there stays.
pub fn upload(
    doc: &LoroDoc,
    folder: Option<TreeID>,
    name: &str,
    new: Content<'_>,
) -> LoroResult<TreeID> {
    let folder = drive_files::rescue::home_for(doc, folder)?;
    let there = tree::children(doc, folder);
    if let Some(same) = there.iter().find(|e| e.name == name && e.hash == new.hash) {
        return Ok(same.id);
    }
    let free = tree::unused_name(name, |n| there.iter().any(|e| e.name == n));
    let id = tree::create_file(doc, folder, &free)?;
    tree::set_content(doc, id, new.size, new.hash)?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(doc: &LoroDoc) -> Vec<(String, String)> {
        let mut all: Vec<_> = tree::children(doc, None)
            .into_iter()
            .map(|e| (e.name, e.hash))
            .collect();
        all.sort();
        all
    }

    #[test]
    fn an_upload_never_replaces_another_file() {
        let doc = LoroDoc::new();
        let c = |hash| Content { hash, size: 3 };
        let a = upload(&doc, None, "photo.jpg", c("aaa")).unwrap();
        // The same picture picked again is there already.
        assert_eq!(upload(&doc, None, "photo.jpg", c("aaa")).unwrap(), a);
        // Another one that happens to have its name, a folder, a page.
        upload(&doc, None, "photo.jpg", c("bbb")).unwrap();
        tree::mkdir(&doc, None, "Takes").unwrap();
        upload(&doc, None, "Takes", c("ccc")).unwrap();
        tree::create_page(&doc, None, "Ideas.md", "p1").unwrap();
        upload(&doc, None, "Ideas.md", c("ddd")).unwrap();
        let at = |n: &str, h: &str| (n.to_string(), h.to_string());
        assert_eq!(
            names(&doc),
            [
                at("Ideas (2).md", "ddd"),
                at("Ideas.md", ""),
                at("Takes", ""),
                at("Takes (2)", "ccc"),
                at("photo (2).jpg", "bbb"),
                at("photo.jpg", "aaa"),
            ]
        );
    }

    fn edit(text: &str, base: &str) -> Edit {
        Edit {
            space: "home".into(),
            file: "f".into(),
            name: "words.txt".into(),
            bytes: text.into(),
            base: base.into(),
        }
    }

    #[test]
    fn edits_of_one_file_go_one_after_another() {
        let mut e = Edits::default();
        assert!(e.add(edit("one", "v0")));
        assert!(!e.add(edit("two", "one")), "the first is on its way");
        assert_eq!(e.first("f").unwrap().bytes, b"one");
        e.sent("f");
        assert_eq!(e.first("f").unwrap(), edit("two", "one"));
        assert_eq!(e.state("f"), Some(Ok(())));
        e.sent("f");
        assert_eq!((e.first("f"), e.state("f")), (None, None));
    }

    #[test]
    fn an_edit_that_did_not_go_stays_until_it_does() {
        let mut e = Edits::default();
        e.add(edit("one", "v0"));
        assert!(!e.refused("f", "no connection".into()));
        assert_eq!(e.state("f"), Some(Err("no connection".into())));
        let left = ("home".into(), "f".into(), "words.txt".into());
        assert_eq!(e.not_saved(), [left]);
        // Typed on and saved again: the last text, from what the Drive has.
        let one = drive_files::hash::of_bytes(b"one");
        assert!(e.add(edit("two", &one)));
        assert!(e.refused("f", "no connection".into()), "the later one");
        assert_eq!(e.first("f").unwrap(), edit("two", "v0"));
        assert!(!e.refused("f", "no connection".into()));
        assert!(e.start("f"), "tried again");
        e.sent("f");
        assert_eq!(e, Edits::default());
    }

    #[test]
    fn an_edit_that_did_not_go_outlasts_one_made_from_another_version() {
        let mut e = Edits::default();
        e.add(edit("one", "v0"));
        assert!(!e.refused("f", "no connection".into()));
        // The file closed, opened again as the Drive has it, and edited.
        assert!(e.add(edit("two", "v0")));
        assert!(!e.refused("f", "no connection".into()));
        assert!(e.start("f"), "tried again");
        assert_eq!(e.first("f").unwrap(), edit("one", "v0"));
        e.sent("f");
        assert_eq!(e.first("f").unwrap(), edit("two", "v0"));
    }

    #[test]
    fn what_is_put_in_a_folder_thrown_away_meanwhile_is_not_in_the_trash() {
        let doc = LoroDoc::new();
        let takes = tree::mkdir(&doc, None, "Takes").unwrap();
        let old = tree::create_file(&doc, Some(takes), "old.txt").unwrap();
        tree::set_content(&doc, old, 1, "v0").unwrap();
        tree::trash(&doc, takes).unwrap();
        let c = |hash| Content { hash, size: 3 };
        let id = upload(&doc, Some(takes), "photo.jpg", c("aaa")).unwrap();
        assert_eq!(tree::path_of(&doc, id), "Takes/photo.jpg");
        let none = HashMap::new();
        new_version(&doc, old, c("edited"), "v0", "browser-1", &none).unwrap();
        assert_eq!(tree::path_of(&doc, old), "Takes/old.txt");
        assert_eq!(tree::entry(&doc, old).unwrap().hash, "edited");
    }

    #[test]
    fn an_edit_made_from_an_old_version_keeps_the_newer_one() {
        let doc = LoroDoc::new();
        let id = tree::create_file(&doc, None, "words.txt").unwrap();
        tree::set_content(&doc, id, 1, "opened here").unwrap();
        tree::set_content(&doc, id, 2, "arrived meanwhile").unwrap();
        let mine = Content {
            hash: "edited here",
            size: 3,
        };
        let none = HashMap::new();
        new_version(&doc, id, mine, "opened here", "browser-1", &none).unwrap();
        let all = names(&doc);
        assert_eq!(all.len(), 2, "{all:?}");
        let hash = |n: &str| {
            all.iter()
                .find(|(name, _)| name == n)
                .map(|(_, h)| h.as_str())
        };
        assert_eq!(hash("words.txt"), Some("edited here"));
        assert!(all.iter().any(|(_, h)| h == "arrived meanwhile"));
    }
}
