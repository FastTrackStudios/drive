//! A Drive file's bytes where no Drive runs on the computer itself: a page
//! in a browser, an app on a phone. They go through the node, whole and in
//! memory, so this is for documents and pictures, not for a day's
//! recordings.

use drive_files::{hash, space, tree};

use super::{Picked, SaveTo};
use crate::loro::{LoroDoc, LoroResult, TreeID};
use crate::{Doc, auth, env, use_doc, use_drive};

const NO_ANSWER: &str = "The Drive could not be reached.";

/// The Drive's files, through its node ([`use_node_files`]).
#[derive(Clone, PartialEq)]
pub struct NodeFiles {
    files: Doc,
    registry: Doc,
}

/// Read and save files of the Drive through its node.
///
/// ```ignore
/// let node = use_node_files();
/// spawn(async move { let bytes = node.read(&picked).await?; … });
/// ```
pub fn use_node_files() -> NodeFiles {
    let org = use_drive().org;
    NodeFiles {
        files: use_doc(drive_files::files_doc(&org)),
        registry: use_doc(drive_files::space_doc(&org)),
    }
}

impl NodeFiles {
    /// A picked file's bytes. An error is a sentence for a person.
    pub async fn read(&self, file: &Picked) -> Result<Vec<u8>, String> {
        match ask("GET", &format!("/blobs/{}", file.hash), None).await {
            Some((200, bytes)) => Ok(bytes),
            Some((404, _)) => Err(format!("{} has not reached the Drive yet.", file.name)),
            Some((status, _)) => Err(format!("The Drive refused it ({status}).")),
            None => Err(NO_ANSWER.into()),
        }
    }

    /// Save bytes where a person said. What it replaces is replaced only
    /// while it still is what they saw; if somebody saved it meanwhile,
    /// this goes beside theirs.
    pub async fn save(&self, to: &SaveTo, bytes: Vec<u8>) -> Result<Picked, String> {
        let (hash, size) = (hash::of_bytes(&bytes), bytes.len() as u64);
        match ask("PUT", &format!("/blobs/{hash}"), Some(bytes)).await {
            Some((200..300, _)) => {}
            Some((status, _)) => return Err(format!("The Drive refused it ({status}).")),
            None => return Err(NO_ANSWER.into()),
        }
        let id = self
            .files
            .edit(|d| put(d, to, size, &hash))
            .map_err(|e| e.to_string())?;
        self.registry
            .edit(|d| space::set_held(d, "node", &hash, Some("stored")))
            .map_err(|e| e.to_string())?;
        let doc = self.files.peek();
        let name = tree::entry(&doc, id).map_or_else(|| to.name.clone(), |e| e.name);
        let id_said = tree::id_string(id);
        Ok(Picked {
            target: format!("file:{id_said}"),
            id: id_said,
            path: tree::path_of(&doc, id),
            name,
            size,
            hash,
            here: false,
        })
    }
}

/// One request to the node, signed in when this person is.
async fn ask(method: &str, url: &str, body: Option<Vec<u8>>) -> Option<(u16, Vec<u8>)> {
    let bearer = auth::bearer();
    let headers: Vec<(&str, &str)> = bearer
        .iter()
        .map(|b| ("authorization", b.as_str()))
        .collect();
    env::http_bytes(method, url, &headers, body).await
}

/// Put content that the node has into the tree: over the file it replaces
/// when that is still the version it was, else as a file of its own.
fn put(doc: &LoroDoc, to: &SaveTo, size: u64, hash: &str) -> LoroResult<TreeID> {
    let same = to.replaces.as_ref().and_then(|old| {
        let id = tree::parse_id(&old.id)?;
        let now = tree::entry(doc, id)?;
        (!tree::in_trash(doc, id) && (now.hash == old.hash || now.hash == hash)).then_some(id)
    });
    let id = match same {
        Some(id) => id,
        None => {
            let folder = folder(doc, &to.folder)?;
            tree::create_file(doc, folder, &to.name)?
        }
    };
    tree::set_content(doc, id, size, hash)?;
    Ok(id)
}

/// The folder at `path`, made where it is missing.
fn folder(doc: &LoroDoc, path: &str) -> LoroResult<Option<TreeID>> {
    let mut at = None;
    for name in path.split('/').filter(|n| !n.is_empty()) {
        at = Some(match tree::lookup(doc, at, name) {
            Some(e) if e.dir => e.id,
            _ => tree::mkdir(doc, at, name)?,
        });
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to(folder: &str, name: &str, replaces: Option<Picked>) -> SaveTo {
        SaveTo {
            target: format!("drive:{folder}/{name}"),
            folder: folder.into(),
            name: name.into(),
            replaces,
        }
    }

    fn seen(doc: &LoroDoc, id: TreeID) -> Picked {
        let e = tree::entry(doc, id).unwrap();
        let id = tree::id_string(id);
        Picked {
            target: format!("file:{id}"),
            id,
            path: String::new(),
            name: e.name,
            size: e.size,
            hash: e.hash,
            here: false,
        }
    }

    #[test]
    fn a_new_file_gets_the_folders_it_needs() {
        let d = LoroDoc::new();
        let notes = tree::mkdir(&d, None, "Notes").unwrap();
        let id = put(&d, &to("Notes/2026", "a.md", None), 3, "h").unwrap();
        assert_eq!(tree::path_of(&d, id), "Notes/2026/a.md");
        assert_eq!(tree::children(&d, None).len(), 1);
        assert_eq!(tree::children(&d, None)[0].id, notes);
        let e = tree::entry(&d, id).unwrap();
        assert_eq!((e.size, e.hash.as_str()), (3, "h"));
    }

    #[test]
    fn a_file_is_replaced_only_while_it_is_what_was_seen() {
        let d = LoroDoc::new();
        let id = put(&d, &to("", "a.md", None), 1, "one").unwrap();
        let was = seen(&d, id);
        let again = put(&d, &to("", "a.md", Some(was.clone())), 2, "two").unwrap();
        assert_eq!(again, id);

        // Somebody saved it meanwhile: theirs stays.
        let beside = put(&d, &to("", "a.md", Some(was)), 3, "three").unwrap();
        assert_ne!(beside, id);
        assert_eq!(tree::entry(&d, id).unwrap().hash, "two");
        assert_eq!(tree::entry(&d, beside).unwrap().hash, "three");
        assert_eq!(tree::children(&d, None).len(), 2);

        // In the Trash it is not saved over either.
        let was = seen(&d, id);
        tree::trash(&d, id).unwrap();
        let new = put(&d, &to("", "a.md", Some(was)), 4, "four").unwrap();
        assert_ne!(new, id);
        assert_eq!(tree::entry(&d, id).unwrap().hash, "two");
    }
}
