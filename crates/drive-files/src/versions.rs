//! Files there are two versions of, as a person sees them: a conflict copy
//! ([`crate::conflicts`]) with the file it is a version of still beside it.
//! Read from the names alone, so every device sees the same ones, and it is
//! over once either of the two is gone or renamed: which is what settling it
//! does ([`keep_file`], [`keep_copy`], [`keep_both`]).

use std::collections::HashSet;

use loro::{LoroDoc, LoroResult, TreeID};

use crate::conflicts::{self, Content, Copy, Saver};
use crate::tree::{self, Entry};

/// A file and one conflict copy of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Two {
    /// The folder they are in, from where was looked (empty: that folder).
    pub at: String,
    pub file: Entry,
    pub copy: Entry,
    /// What the copy's name says.
    pub said: Copy,
}

/// The ones in a folder (`None`: the top), not in the folders in it.
pub fn in_folder(doc: &LoroDoc, folder: Option<TreeID>) -> Vec<Two> {
    pairs(&tree::children(doc, folder), "")
}

/// The ones in a folder and everything in it.
pub fn under(doc: &LoroDoc, folder: TreeID) -> Vec<Two> {
    let mut out = Vec::new();
    let mut todo = vec![(folder, String::new())];
    while let Some((id, at)) = todo.pop() {
        let entries = tree::children(doc, Some(id));
        out.extend(pairs(&entries, &at));
        todo.extend(entries.into_iter().filter(|e| e.dir).map(|e| {
            let at = if at.is_empty() {
                e.name
            } else {
                format!("{at}/{}", e.name)
            };
            (e.id, at)
        }));
    }
    out.sort_by(|a, b| {
        (&a.at, &a.file.name, &a.copy.name).cmp(&(&b.at, &b.file.name, &b.copy.name))
    });
    out
}

/// How many files these are (one can have several copies).
pub fn files(two: &[Two]) -> usize {
    two.iter().map(|t| t.file.id).collect::<HashSet<_>>().len()
}

/// Settle on the version the file has: the copy goes to the Trash. `false`:
/// it was there already.
pub fn keep_file(doc: &LoroDoc, copy: TreeID) -> LoroResult<bool> {
    tree::trash(doc, copy)
}

/// Settle on the copy's version: the file gets it and stays the same file
/// (every link to it holds), and the version it had goes to the Trash, under
/// the file's name. `false`, and nothing is done, when either has no bytes
/// yet, or is gone.
pub fn keep_copy(doc: &LoroDoc, file: TreeID, copy: TreeID, by: Saver<'_>) -> LoroResult<bool> {
    let has_bytes = |id| tree::entry(doc, id).filter(|e| !e.hash.is_empty() && e.page.is_empty());
    let (Some(old), Some(new)) = (has_bytes(file), has_bytes(copy)) else {
        return Ok(false);
    };
    let content = Content {
        hash: &new.hash,
        size: new.size,
    };
    // Over the version it has knowingly: none is put beside the file again.
    conflicts::save(doc, file, content, Some(&old.hash), by)?;
    tree::set_content(doc, copy, old.size, &old.hash)?;
    tree::rename(doc, copy, tree::parent_of(doc, copy), &old.name)?;
    tree::trash(doc, copy)
}

/// Settle on both: the copy becomes a file of its own, under the first free
/// name of `name (DEVICE).ext`, `name (DEVICE 2).ext`. `false`: its name is
/// no conflict copy's.
pub fn keep_both(doc: &LoroDoc, copy: TreeID) -> LoroResult<bool> {
    let Some(said) = tree::entry(doc, copy).and_then(|e| conflicts::parse(&e.name)) else {
        return Ok(false);
    };
    let folder = tree::parent_of(doc, copy);
    let there: HashSet<String> = tree::children(doc, folder)
        .into_iter()
        .map(|e| e.name)
        .collect();
    let mut name = tagged(&said.of, &said.device);
    let mut n = 2;
    while there.contains(&name) {
        name = tagged(&said.of, &format!("{} {n}", said.device));
        n += 1;
    }
    tree::rename(doc, copy, folder, &name)?;
    Ok(true)
}

/// `name.ext` → `name (TAG).ext`.
fn tagged(name: &str, tag: &str) -> String {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => format!("{stem} ({tag}).{ext}"),
        _ => format!("{name} ({tag})"),
    }
}

fn pairs(entries: &[Entry], at: &str) -> Vec<Two> {
    let files = || entries.iter().filter(|e| !e.dir);
    files()
        .filter_map(|copy| {
            let said = conflicts::parse(&copy.name)?;
            let file = files().find(|e| e.name == said.of)?;
            Some(Two {
                at: at.to_string(),
                file: file.clone(),
                copy: copy.clone(),
                said,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file with content `bytes`.
    fn file(doc: &LoroDoc, folder: Option<TreeID>, name: &str, bytes: &str) -> TreeID {
        let id = tree::create_file(doc, folder, name).unwrap();
        let hash = crate::hash::of_bytes(bytes.as_bytes());
        tree::set_content(doc, id, bytes.len() as u64, &hash).unwrap();
        id
    }

    #[test]
    fn a_copy_counts_while_its_file_is_beside_it() {
        let doc = LoroDoc::new();
        let songs = tree::mkdir(&doc, None, "Songs").unwrap();
        let demo = tree::mkdir(&doc, Some(songs), "Demo").unwrap();
        let mix = file(&doc, Some(demo), "mix.rpp", "a");
        file(
            &doc,
            Some(demo),
            "mix (conflict Laptop 2026-12-29).rpp",
            "b",
        );
        file(
            &doc,
            Some(demo),
            "mix (conflict Laptop 2026-12-29 2).rpp",
            "c",
        );
        // Its file is elsewhere, or a folder has that name: no conflict.
        file(
            &doc,
            Some(songs),
            "mix (conflict Laptop 2026-12-29).rpp",
            "d",
        );
        file(&doc, Some(songs), "Demo (conflict Laptop 2026-12-29)", "e");

        assert!(in_folder(&doc, Some(songs)).is_empty());
        assert_eq!(in_folder(&doc, Some(demo)).len(), 2);
        let all = under(&doc, songs);
        assert_eq!(all.len(), 2);
        assert_eq!(files(&all), 1);
        assert_eq!((all[0].at.as_str(), all[0].file.id), ("Demo", mix));
        assert_eq!(all[0].said.device, "Laptop");

        tree::trash(&doc, mix).unwrap();
        assert!(under(&doc, songs).is_empty());
    }

    fn hash(bytes: &str) -> String {
        crate::hash::of_bytes(bytes.as_bytes())
    }

    /// The hashes in the Trash, by name.
    fn trashed(doc: &LoroDoc) -> Vec<(String, String)> {
        let bin = tree::lookup(doc, None, tree::TRASH).map(|e| e.id);
        let there = bin.map(|bin| tree::children(doc, Some(bin)));
        let there = there.unwrap_or_default().into_iter();
        there.map(|e| (e.name, e.hash)).collect()
    }

    /// `mix.rpp` as the studio saved it, and the laptop's version beside it.
    fn two_mixes() -> (LoroDoc, TreeID, TreeID) {
        let doc = LoroDoc::new();
        let mix = file(&doc, None, "mix.rpp", "studio's");
        let copy = file(
            &doc,
            None,
            "mix (conflict Laptop 2026-12-29).rpp",
            "laptop's",
        );
        (doc, mix, copy)
    }

    #[test]
    fn keeping_the_file_trashes_the_copy_alone() {
        let (doc, mix, copy) = two_mixes();
        assert!(keep_file(&doc, copy).unwrap());
        assert_eq!(tree::entry(&doc, mix).unwrap().hash, hash("studio's"));
        let trash = trashed(&doc);
        assert_eq!(trash.len(), 1, "{trash:?}");
        assert_eq!(trash[0].1, hash("laptop's"));
        assert!(in_folder(&doc, None).is_empty());
    }

    #[test]
    fn keeping_the_copy_keeps_the_file_the_same_file() {
        let (doc, mix, copy) = two_mixes();
        let names = std::collections::HashMap::new();
        let by = Saver {
            device: "app-1",
            names: &names,
        };
        assert!(keep_copy(&doc, mix, copy, by).unwrap());
        let kept = tree::entry(&doc, mix).unwrap();
        assert_eq!(
            (kept.name.as_str(), kept.hash),
            ("mix.rpp", hash("laptop's"))
        );
        assert_eq!(trashed(&doc), [("mix.rpp".to_string(), hash("studio's"))]);
        assert!(in_folder(&doc, None).is_empty());
        // Settled for good: no version turns up beside it later.
        assert_eq!(conflicts::saved_by(&doc, mix).as_deref(), Some("app-1"));
        doc.commit();
        let all = conflicts::History::since(&doc, &loro::VersionVector::default());
        let again =
            conflicts::keep_displaced(&doc, [mix], &all, &names, &Default::default()).unwrap();
        assert!(again.is_empty(), "{again:?}");
    }

    #[test]
    fn a_version_still_on_its_way_is_not_kept_over_one_that_is_there() {
        let (doc, mix, _) = two_mixes();
        let coming = tree::create_file(&doc, None, "mix (conflict Laptop 2026-12-30).rpp").unwrap();
        let names = std::collections::HashMap::new();
        let by = Saver {
            device: "app-1",
            names: &names,
        };
        assert!(!keep_copy(&doc, mix, coming, by).unwrap());
        assert_eq!(tree::entry(&doc, mix).unwrap().hash, hash("studio's"));
        assert!(trashed(&doc).is_empty());
    }

    #[test]
    fn keeping_both_gives_the_copy_a_name_of_its_own() {
        let (doc, _, copy) = two_mixes();
        file(&doc, None, "mix (Laptop).rpp", "another");
        assert!(keep_both(&doc, copy).unwrap());
        assert_eq!(tree::entry(&doc, copy).unwrap().name, "mix (Laptop 2).rpp");
        assert!(in_folder(&doc, None).is_empty());
        assert!(trashed(&doc).is_empty());
        assert!(!keep_both(&doc, copy).unwrap(), "settled already");
    }
}
