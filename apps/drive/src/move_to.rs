//! "Move to…": files and folders of the Drive into another of its folders,
//! chosen in a sheet by walking the tree. One edit, with an Undo.

use std::rc::Rc;

use app_shell::gestures::Detent;
use app_shell::ui::{Icon, IconView, SheetSpec, Shell, icons, use_shell};
use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc};
use drive_files::adopt::{self, Adoption};
use drive_files::working::{self, WorkingCopy};
use drive_files::{files_doc, projects, space_doc, tree};
use loro::{LoroDoc, TreeID};

use crate::browser::icon;
use crate::common::{counted, undoable};
use crate::folder::{NewFolder, as_window};
use crate::items::natural;
use crate::nav::Nav;
use crate::select;

/// A folder with an arrow into it.
pub const MOVE: Icon = Icon(&[
    "M2 9V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H20a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H2",
    "M2 13h10",
    "m9 16 3-3-3-3",
]);

/// Ask where `ids` go, beginning at the folder the first of them is in.
pub fn ask(shell: Shell, nav: Nav, space: String, ids: Vec<TreeID>) {
    let ids = Rc::new(ids);
    as_window(|| {
        shell.open_sheet(
            SheetSpec::new(move |()| {
                rsx! {
                    MoveTo { nav, space: space.clone(), ids: ids.clone() }
                }
            })
            .title("Move to")
            .detents(Detent::Medium, &[Detent::Medium, Detent::Large]),
        );
    });
}

/// Whether these can go to another folder here: a folder that leads to one
/// kept on a computer is found by where it is, and stays.
pub fn movable(files: &LoroDoc, adoptions: &[Adoption], ids: &[TreeID]) -> bool {
    !ids.is_empty()
        && ids.iter().all(|&id| {
            let path = tree::path_of(files, id);
            matches!(adopt::place(adoptions, &path), adopt::Place::Outside)
        })
}

/// The folders `ids` stay out of because both are in a folder of their own
/// on one computer's disk: there everything would be on it twice.
fn twice(files: &LoroDoc, copies: &[WorkingCopy], ids: &[TreeID]) -> Vec<TreeID> {
    let roots: Vec<(TreeID, &str)> = copies
        .iter()
        .filter_map(|w| Some((tree::parse_id(&w.root)?, w.device.as_str())))
        .collect();
    let goes = |root: TreeID| ids.iter().any(|&id| tree::is_within(files, root, id));
    let on: Vec<&str> = (roots.iter())
        .filter(|(root, _)| goes(*root))
        .map(|(_, device)| *device)
        .collect();
    (roots.iter())
        .filter(|(root, device)| !goes(*root) && on.contains(device))
        .map(|(root, _)| *root)
        .collect()
}

/// The folders in `at` that `ids` could go into, or through.
fn folders(
    files: &LoroDoc,
    adoptions: &[Adoption],
    copies: &[WorkingCopy],
    ids: &[TreeID],
    at: Option<TreeID>,
) -> Vec<(TreeID, String)> {
    let twice = twice(files, copies, ids);
    let within = at.map(|id| tree::path_of(files, id)).unwrap_or_default();
    let mut found: Vec<(TreeID, String)> = tree::children(files, at)
        .into_iter()
        .filter(|e| e.dir && !ids.contains(&e.id) && !twice.contains(&e.id))
        .filter(|e| at.is_some() || e.name != tree::TRASH)
        // A folder kept on a computer is that computer's to fill.
        .filter(|e| {
            let path = adopt::join(&within, &e.name);
            !matches!(adopt::place(adoptions, &path), adopt::Place::Inside { .. })
        })
        .map(|e| (e.id, e.name))
        .collect();
    found.sort_by(|a, b| natural(&a.1, &b.1));
    found
}

/// Whether `to` can take `ids`: the rules of [`folders`], asked of one.
pub fn takes(
    files: &LoroDoc,
    adoptions: &[Adoption],
    copies: &[WorkingCopy],
    ids: &[TreeID],
    to: Option<TreeID>,
) -> bool {
    if !ids.iter().any(|&id| tree::parent_of(files, id) != to) {
        return false;
    }
    let Some(to) = to else { return true };
    let path = tree::path_of(files, to);
    let shut = ids.iter().copied().chain(twice(files, copies, ids));
    tree::entry(files, to).is_some_and(|e| e.dir)
        && !tree::in_trash(files, to)
        && !matches!(adopt::place(adoptions, &path), adopt::Place::Inside { .. })
        && !shut.into_iter().any(|f| tree::is_within(files, to, f))
}

/// The folder's name, the top's being Drive.
fn name_of(files: &LoroDoc, at: Option<TreeID>) -> String {
    at.and_then(|id| tree::entry(files, id))
        .map_or_else(|| "Drive".to_string(), |e| e.name)
}

#[component]
fn MoveTo(nav: Nav, space: String, ids: Rc<Vec<TreeID>>) -> Element {
    let shell = use_shell();
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let mut at = use_signal(|| {
        let first = ids.first().copied();
        first.and_then(|id| tree::parent_of(&files.peek(), id))
    });
    let doc = files.loro();
    // Thrown away meanwhile, by somebody else: back at the top.
    let here = at().filter(|&id| tree::entry(&doc, id).is_some() && !tree::in_trash(&doc, id));
    let list = {
        let r = reg.loro();
        let copies = working::working_copies(&r);
        folders(&doc, &adopt::adoptions(&r), &copies, &ids, here)
    };
    let name = name_of(&doc, here);
    let there = ids.iter().all(|&id| tree::parent_of(&doc, id) == here);
    let up = here.map(|id| tree::parent_of(&doc, id));
    let (to_files, to_reg) = (files.clone(), reg.clone());
    rsx! {
        div { class: "moveto",
            div { class: "movehead",
                if let Some(up) = up {
                    button {
                        class: "moveback",
                        title: "Back",
                        "aria-label": "Back to {name_of(&doc, up)}",
                        onclick: move |_| at.set(up),
                        IconView { icon: crate::phone::BACK, size: 22.0 }
                    }
                }
                b { "{name}" }
                NewFolder { key: "{here:?}", files, cur: here, on_made: move |id| at.set(Some(id)) }
            }
            div { class: "sheetlist movelist",
                for (id, name) in list {
                    button {
                        key: "{id}",
                        class: "sheetrow",
                        onclick: move |_| at.set(Some(id)),
                        img { class: "sicon", src: icon("Folder"), alt: "", draggable: false }
                        span { class: "rowname", "{name}" }
                        IconView { icon: icons::CHEVRON_RIGHT, size: 18.0 }
                    }
                }
            }
            button {
                class: "primary wide",
                disabled: there,
                onclick: move |_| {
                    shell.close_top_sheet();
                    go(shell, nav, &to_files, &to_reg, &ids, here);
                },
                if there { "Already here" } else { "Move here" }
            }
        }
    }
}

/// The folders among `ids`, and their paths now.
fn paths(doc: &LoroDoc, ids: &[TreeID]) -> Vec<(TreeID, String)> {
    let dirs = ids
        .iter()
        .filter(|&&id| tree::entry(doc, id).is_some_and(|e| e.dir));
    dirs.map(|&id| (id, tree::path_of(doc, id))).collect()
}

/// The projects that a moved folder is part of find it where it is now.
fn follow(files: &Doc, reg: &Doc, was: &[(TreeID, String)]) {
    let moved: Vec<(&String, String)> = {
        let doc = files.peek();
        was.iter()
            .map(|(id, from)| (from, tree::path_of(&doc, *id)))
            .filter(|(from, to)| *from != to)
            .collect()
    };
    if !moved.is_empty() {
        reg.edit(|d| {
            for (from, to) in &moved {
                let _ = projects::follow_in_tree(d, from, to);
            }
        });
    }
}

/// Move them, say so and offer it back.
pub fn go(shell: Shell, nav: Nav, files: &Doc, reg: &Doc, ids: &[TreeID], to: Option<TreeID>) {
    let was = paths(&files.peek(), ids);
    let kept = adopt::adoptions(&reg.peek());
    let moved = files
        .edit(|d| tree::move_all(d, ids, to, &kept))
        .unwrap_or_default();
    if moved.is_empty() {
        shell.toast("That could not be moved");
        return;
    }
    follow(files, reg, &was);
    if !*nav.preview.peek() {
        select::clear(nav);
    }
    let words = {
        let doc = files.peek();
        let what = match moved.as_slice() {
            [one] => tree::entry(&doc, one.id).map_or_else(String::new, |e| e.name),
            many => counted(many.len(), "item"),
        };
        format!("{what} moved to {}", name_of(&doc, to))
    };
    let (files, reg) = (files.clone(), reg.clone());
    undoable(shell, words, move |()| {
        let ids: Vec<TreeID> = moved.iter().map(|m| m.id).collect();
        let was = paths(&files.peek(), &ids);
        let kept = adopt::adoptions(&reg.peek());
        if files.edit(|d| tree::move_back(d, &moved, &kept)).is_err() {
            shell.toast("Some could not be put back.");
        }
        follow(&files, &reg, &was);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept_at(at: &str) -> Adoption {
        Adoption {
            at: at.into(),
            location: "l1".into(),
            sub: String::new(),
            by: "d1".into(),
            added: 1,
        }
    }

    #[test]
    fn folders_that_can_take_something_are_offered() {
        let d = LoroDoc::new();
        let songs = tree::mkdir(&d, None, "Songs").unwrap();
        let takes = tree::mkdir(&d, None, "Take 10").unwrap();
        tree::mkdir(&d, None, "Take 9").unwrap();
        tree::mkdir(&d, None, "Archive").unwrap();
        let old = tree::create_file(&d, None, "old.txt").unwrap();
        tree::trash(&d, old).unwrap();
        let kept = kept_at("Archive");
        let names = |ids: &[TreeID], at| -> Vec<String> {
            folders(&d, std::slice::from_ref(&kept), &[], ids, at)
                .into_iter()
                .map(|(_, name)| name)
                .collect()
        };
        // Not into itself, the Trash or a computer's own folder.
        assert_eq!(names(&[songs], None), ["Take 9", "Take 10"]);
        assert_eq!(names(&[old], None), ["Songs", "Take 9", "Take 10"]);
        assert!(names(&[songs], Some(takes)).is_empty());
        assert_eq!(name_of(&d, None), "Drive");
        assert_eq!(name_of(&d, Some(takes)), "Take 10");
    }

    #[test]
    fn a_folder_takes_what_is_let_go_on_it() {
        let d = LoroDoc::new();
        let songs = tree::mkdir(&d, None, "Songs").unwrap();
        let demos = tree::mkdir(&d, Some(songs), "Demos").unwrap();
        let films = tree::mkdir(&d, None, "Films").unwrap();
        let note = tree::create_file(&d, Some(songs), "note.txt").unwrap();
        let old = tree::mkdir(&d, None, "Old").unwrap();
        tree::trash(&d, old).unwrap();
        let bin = tree::lookup(&d, None, tree::TRASH).unwrap().id;
        let kept = [kept_at("Films")];
        let ok = |ids: &[TreeID], to| takes(&d, &kept, &[], ids, to);
        assert!(ok(&[note], None) && ok(&[note], Some(demos)));
        // Some of them are there already: the others go.
        assert!(ok(&[note, demos], None) && ok(&[note, films], None));
        // Where it is, itself and what is in it, a file, the Trash, a
        // computer's own folder.
        assert!(!ok(&[note], Some(songs)));
        assert!(!ok(&[songs], Some(songs)) && !ok(&[songs], Some(demos)));
        assert!(!ok(&[demos], Some(note)));
        assert!(!ok(&[note], Some(bin)) && !ok(&[note], Some(old)));
        assert!(!ok(&[note], Some(films)));
        // Nor a folder inside another copy on the same disk.
        let copy = |root: TreeID| WorkingCopy {
            root: tree::id_string(root),
            device: "studio".into(),
            location: "l1".into(),
            sub: String::new(),
            added: 1,
        };
        let inner = tree::mkdir(&d, None, "Inner").unwrap();
        let copies = [copy(inner), copy(songs)];
        assert!(!takes(&d, &[], &copies, &[inner], Some(demos)));
    }

    #[test]
    fn a_folder_with_a_copy_stays_out_of_another_copy_on_that_disk() {
        let d = LoroDoc::new();
        let [songs, films, notes] =
            ["Songs", "Films", "Notes"].map(|name| tree::mkdir(&d, None, name).unwrap());
        let demo = tree::mkdir(&d, Some(songs), "Demo").unwrap();
        let copy = |root: TreeID, device: &str| WorkingCopy {
            root: tree::id_string(root),
            device: device.into(),
            location: "l1".into(),
            sub: String::new(),
            added: 1,
        };
        let offered = |copies: &[WorkingCopy], ids: &[TreeID]| -> Vec<String> {
            let all = folders(&d, &[], copies, ids, None).into_iter();
            all.map(|(_, name)| name).collect()
        };
        let one = [copy(demo, "studio"), copy(films, "studio")];
        assert_eq!(offered(&one, &[songs]), ["Notes"]);
        assert_eq!(offered(&one, &[notes]), ["Films", "Songs"]);
        // On two computers each has it once.
        let two = [copy(demo, "studio"), copy(films, "laptop")];
        assert_eq!(offered(&two, &[songs]), ["Films", "Notes"]);
    }

    #[test]
    fn a_folder_on_the_way_to_a_computers_stays() {
        let d = LoroDoc::new();
        let studio = tree::mkdir(&d, None, "Studio").unwrap();
        let notes = tree::mkdir(&d, Some(studio), "Notes").unwrap();
        let kept = [kept_at("Studio/Archive")];
        assert!(!movable(&d, &kept, &[studio]));
        assert!(!movable(&d, &kept, &[notes, studio]));
        assert!(movable(&d, &kept, &[notes]));
        assert!(!movable(&d, &kept, &[]));
    }
}
