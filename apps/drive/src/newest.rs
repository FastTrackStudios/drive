//! A project's newest files: what changed last in its folders, in the Drive
//! and on the computers (`/recent` on the node, which a computer that is off
//! does not keep from answering).

use std::cmp::Reverse;
use std::collections::HashSet;

use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc};
use drive_files::{files_doc, space_doc, tree};
use drive_spine as spine;
use drive_spine::kinds::Kinds;
use serde::Deserialize;

use crate::browser::{Hit, Item, Src, enc, tree_item};
use crate::common::ask;

/// At most this many of a project's folders on computers are asked for,
/// one after the other.
const ASKED: usize = 6;

/// The documents a project is read from, opened once for a page.
#[derive(Clone, PartialEq)]
pub struct Sources {
    pub space: String,
    /// The org's registry: its projects, computers and folders.
    pub reg: Doc,
    /// Its Drive tree.
    pub files: Doc,
    /// The kinds of files.
    pub spine: Doc,
}

pub fn use_sources(space: &str) -> Sources {
    Sources {
        space: space.to_string(),
        reg: use_doc(space_doc(space)),
        files: use_doc(files_doc(space)),
        spine: use_doc(spine::spine_doc(space)),
    }
}

/// The folders of a project to look in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Folders {
    /// Paths in the Drive tree.
    pub tree: Vec<String>,
    /// On computers: a location, the path in it, and which index of the
    /// location this is (a new one is asked again).
    pub computers: Vec<(String, String, String)>,
    /// The computers that are on, where the page says what can be had now.
    pub up: Vec<String>,
}

/// The newest files of these folders, newest first, at most `limit`; `None`
/// while they are asked for. Folders nobody answers for add nothing.
pub fn use_newest(from: &Sources, folders: Folders, limit: usize) -> Option<Vec<Item>> {
    let from = from.clone();
    let newest = use_resource(use_reactive!(|(folders, limit)| {
        let from = from.clone();
        // Read here, so a change in the tree reads it again.
        let files = (!folders.tree.is_empty()).then(|| from.files.loro());
        async move {
            let kinds = Kinds::load(&from.spine.peek());
            let reg = from.reg.peek();
            let mut found = Vec::new();
            if let Some(files) = files {
                for folder in &folders.tree {
                    let mut inside = tree::files_under(&files, folder);
                    inside.sort_by_key(|(_, e)| Reverse(e.mtime));
                    found.extend(
                        inside
                            .iter()
                            .take(limit * 2)
                            .map(|(path, e)| tree_item(e, path, &reg, &folders.up, &kinds)),
                    );
                }
            }
            for (location, path, _) in folders.computers.iter().take(ASKED) {
                let Some(hits) = recent(&from.space, location, path, limit * 2).await else {
                    break;
                };
                found.extend(hits.iter().map(|h| h.item(&kinds)));
            }
            newest_of(found, limit)
        }
    }));
    newest()
}

/// The newest files of a folder on a computer; `None` when the node does
/// not answer, or not this person.
async fn recent(space: &str, location: &str, path: &str, limit: usize) -> Option<Vec<Hit>> {
    #[derive(Deserialize)]
    struct Answer {
        entries: Vec<Hit>,
    }
    let url = format!(
        "/recent?space={}&location={}&path={}&limit={limit}",
        enc(space),
        enc(location),
        enc(path)
    );
    ask::<Answer>(url).await.map(|a| a.entries)
}

/// The newest of these, each content once: a project can have a folder and
/// one inside it, or a folder and its backup.
fn newest_of(mut items: Vec<Item>, limit: usize) -> Vec<Item> {
    items.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.name.cmp(&b.name)));
    let mut seen = HashSet::new();
    items.retain(|i| i.mtime > 0 && seen.insert(content(i)));
    items.truncate(limit);
    items
}

/// What tells two files apart: what is in them where that is known.
fn content(i: &Item) -> String {
    match &i.src {
        Src::Index { sampled, .. } if !sampled.is_empty() => format!("s{sampled}/{}", i.size),
        Src::Tree { hash, .. } if !hash.is_empty() => format!("h{hash}"),
        _ => i.key(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(path: &str, sampled: &str, mtime: i64) -> Item {
        let kinds = Kinds::load(&loro::LoroDoc::new());
        let name = path.rsplit('/').next().unwrap_or(path);
        Item {
            name: name.to_string(),
            dir: false,
            size: 10,
            mtime,
            kind: kinds.of_file(name, false).clone(),
            src: Src::Index {
                location: "music".into(),
                path: path.into(),
                sampled: sampled.into(),
            },
            at: String::new(),
            online: true,
            copies: 1,
            kept: None,
            available: None,
        }
    }

    #[test]
    fn the_newest_come_first_and_each_file_once() {
        let found = vec![
            at("Song/old.wav", "o", 10),
            at("Song/Mixes/v2.wav", "v2", 30),
            // The same file through the folder inside, and its backup.
            at("Song/Mixes/v2.wav", "v2", 30),
            at("Backup/Mixes/v2.wav", "v2", 29),
            // Not hashed yet: told apart by where they are.
            at("Song/a.txt", "", 20),
            at("Song/Notes/a.txt", "", 20),
            // No time known.
            at("Song/never.wav", "n", 0),
        ];
        let names = |limit: usize| -> Vec<String> {
            newest_of(found.clone(), limit)
                .into_iter()
                .map(|i| i.name)
                .collect()
        };
        assert_eq!(names(9), ["v2.wav", "a.txt", "a.txt", "old.wav"]);
        assert_eq!(names(1), ["v2.wav"]);
    }
}
