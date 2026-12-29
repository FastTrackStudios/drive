//! What the app puts in a Drive tree: a new version of a file (the viewer's
//! edits) and new files (uploads). Neither takes the place of something
//! somebody else put there.

use std::collections::HashMap;

use drive_files::conflicts::{self, Content, Saver};
use drive_files::tree;
use loro::{LoroDoc, LoroResult, TreeID};

const DEVICE: &str = "drive.saver";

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
