//! Keeping a folder of the Drive on a computer: "Keep offline on" in a
//! folder's inspector, a box per device, with how much of the folder each
//! has already.

use dioxus::prelude::*;
use drive_dioxus::use_doc;
use drive_files::placement::{Role, under};
use drive_files::standing;
use drive_files::{files_doc, space, space_doc, tree, working};
use loro::{LoroDoc, TreeID};

use crate::browser::{Item, Src, device_icon, icon, online};

/// A folder of the tree: where it is, and the contents of every file in it.
#[derive(Clone, Debug, PartialEq)]
struct Folder {
    /// Its path, as the listings show it (how a registry names the folders
    /// a device keeps).
    path: String,
    /// Its tree id, then those of the folders above it.
    ids: Vec<String>,
    /// Each file's content hash (one still without its bytes is left out:
    /// no device can keep it yet).
    hashes: Vec<String>,
}

/// Whether a device keeps a folder, and because of what.
#[derive(Clone, Debug, PartialEq)]
enum Keeps {
    No,
    /// Switched on for the folder.
    Yes,
    /// Switched on for a folder above it (its path; empty: all of Drive).
    Above(String),
    /// A working copy there has the files in place.
    InPlace,
    /// A storage server: it keeps every file.
    Everything,
}

impl Keeps {
    /// Whether the box is the reader's to change.
    fn can_change(&self) -> bool {
        matches!(self, Keeps::No | Keeps::Yes)
    }

    /// What it is kept with, when that is not this folder's own box.
    fn with(&self) -> Option<String> {
        match self {
            Keeps::No | Keeps::Yes => None,
            Keeps::Above(p) if p.is_empty() => Some("all of Drive".into()),
            Keeps::Above(p) => Some(format!("with {}", p.rsplit('/').next().unwrap_or(p))),
            Keeps::InPlace => Some("working copy".into()),
            Keeps::Everything => Some("keeps everything".into()),
        }
    }
}

/// One device's row.
#[derive(Clone, Debug, PartialEq)]
struct Row {
    device: space::Device,
    keeps: Keeps,
    /// How many of the folder's files it has.
    here: usize,
    /// Its disk has no room for all it is to keep.
    full: bool,
}

/// The listed names from the top down to `id`, and its tree id with those
/// above it. `None`: it is not in the tree (any more).
fn place_of(files: &LoroDoc, id: TreeID) -> Option<(String, Vec<String>)> {
    let mut names = Vec::new();
    let mut ids = Vec::new();
    let mut at = Some(id);
    while let Some(cur) = at {
        let parent = tree::parent_of(files, cur);
        let listed = tree::children(files, parent);
        names.push(listed.into_iter().find(|e| e.id == cur)?.name);
        ids.push(tree::id_string(cur));
        at = parent;
    }
    names.reverse();
    Some((names.join("/"), ids))
}

/// Folder `id` in one pass over what is in it. `None`: no such folder, or
/// it is in the Trash.
fn folder(files: &LoroDoc, id: &str) -> Option<Folder> {
    let id = tree::parse_id(id)?;
    if tree::in_trash(files, id) {
        return None;
    }
    let (path, ids) = place_of(files, id)?;
    let mut hashes = Vec::new();
    let mut open = vec![id];
    while let Some(dir) = open.pop() {
        for e in tree::children(files, Some(dir)) {
            if e.dir {
                open.push(e.id);
            } else if !e.hash.is_empty() {
                hashes.push(e.hash);
            }
        }
    }
    Some(Folder { path, ids, hashes })
}

/// Whether, and why, `device` keeps folder `f`.
fn keeps(reg: &LoroDoc, device: &space::Device, f: &Folder) -> Keeps {
    if Role::of(&device.roles) == Role::StorageServer {
        return Keeps::Everything;
    }
    let active = space::active(reg, &device.id);
    let own = |a: &&String| a.trim_matches('/') == f.path;
    if let Some(above) = active.iter().find(|a| !own(a) && under(&f.path, a)) {
        return Keeps::Above(above.trim_matches('/').to_string());
    }
    if active.iter().any(|a| own(&a)) {
        return Keeps::Yes;
    }
    let in_place = working::working_copies(reg)
        .iter()
        .any(|w| w.device == device.id && f.ids.contains(&w.root));
    if in_place { Keeps::InPlace } else { Keeps::No }
}

/// Every device of the space, with whether it keeps folder `f`.
fn rows(reg: &LoroDoc, f: &Folder) -> Vec<Row> {
    let row = |device: space::Device| Row {
        keeps: keeps(reg, &device, f),
        here: space::count_held(reg, &device.id, f.hashes.iter().map(String::as_str)),
        full: standing::of_queue(reg, &device.id).is_some_and(|s| s.no_room > 0),
        device,
    };
    space::devices(reg).into_iter().map(row).collect()
}

/// Have `device` keep the folder at `path`, or no longer.
fn keep(reg: &LoroDoc, device: &str, path: &str, on: bool) -> loro::LoroResult<()> {
    let active = space::active(reg, device);
    let mut own = active.iter().filter(|a| a.trim_matches('/') == path);
    if !on {
        return own.try_for_each(|a| space::set_active(reg, device, a, false));
    }
    match own.next() {
        Some(_) => Ok(()),
        None => space::set_active(reg, device, path, true),
    }
}

/// What is said under a device's name: how many of the `of` files it has,
/// and why it keeps them.
fn said(row: &Row, of: usize, up: bool) -> String {
    let kept = row.keeps != Keeps::No;
    let mut words = Vec::new();
    if of > 0 && row.here >= of {
        words.push(format!("all {of} files here"));
    } else if of > 0 && (kept || row.here > 0) {
        words.push(format!("{} of {of} files here", row.here));
        if kept {
            // One that is off fetches the rest once it is on.
            let rest = match (up, row.full) {
                (false, _) => "offline",
                (true, true) => "no room for the rest",
                (true, false) => "fetching",
            };
            words.push(rest.into());
        }
    }
    words.extend(row.keeps.with());
    words.join(" · ")
}

/// "Keep offline on" for a folder of the Drive tree (nothing for any other
/// item).
#[component]
pub fn FolderKeep(space: String, item: Item) -> Element {
    match item.src {
        Src::Tree { id, .. } if item.dir => rsx! {
            KeepOn { space, id }
        },
        _ => rsx! {},
    }
}

/// The box per device for tree folder `id`.
#[component]
fn KeepOn(space: String, id: String) -> Element {
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    // Read again only when the tree changes, and counted only when the
    // tree or the registry does: a folder may hold many thousand files.
    let shown = use_memo(use_reactive!(|(files, id)| folder(&files.loro(), &id)));
    let r = reg.clone();
    let rows = use_memo(use_reactive!(|(r,)| {
        let r = r.loro();
        shown.read().as_ref().map_or_else(Vec::new, |f| rows(&r, f))
    }));
    let up = online(&reg);
    let shown = shown.read();
    let rows = rows.read();
    let (Some(f), false) = (shown.as_ref(), rows.is_empty()) else {
        return rsx! {};
    };
    let of = f.hashes.len();
    rsx! {
        section { class: "isec",
            h4 { "Keep offline on" }
            for row in rows.iter() {
                {
                    let name = row.device.name.clone();
                    let said = said(row, of, up.contains(&row.device.id));
                    let title = match row.keeps.with() {
                        Some(with) => format!("{name}: {with}"),
                        None => format!("{name} fetches everything in this folder and keeps it"),
                    };
                    let (reg, device, path) = (reg.clone(), row.device.id.clone(), f.path.clone());
                    rsx! {
                        label { key: "{row.device.id}", class: "pin", title: "{title}",
                            input {
                                r#type: "checkbox",
                                checked: row.keeps != Keeps::No,
                                disabled: !row.keeps.can_change(),
                                onchange: move |e: FormEvent| {
                                    let on = e.checked();
                                    reg.edit(|d| {
                                        let _ = keep(d, &device, &path, on);
                                    });
                                },
                            }
                            img { class: "sicon", src: icon(device_icon(&row.device)), alt: "" }
                            div { class: "cmain",
                                b { "{name}" }
                                if !said.is_empty() {
                                    span { "{said}" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, role: &str) -> space::Device {
        space::Device {
            id: id.into(),
            name: id.to_uppercase(),
            kind: "laptop".into(),
            os: "linux".into(),
            roles: vec![role.into()],
            approved_by: String::new(),
            added: 1,
        }
    }

    fn file(doc: &LoroDoc, parent: TreeID, name: &str, hash: &str) {
        let f = tree::create_file(doc, Some(parent), name).unwrap();
        if !hash.is_empty() {
            tree::set_content(doc, f, 10, hash).unwrap();
        }
    }

    /// Work/Song (three files, one still without bytes) in the tree, and a
    /// registry with a laptop, a desktop and a storage server.
    fn world() -> (LoroDoc, LoroDoc, TreeID, TreeID) {
        let files = LoroDoc::new();
        let work = tree::mkdir(&files, None, "Work").unwrap();
        let song = tree::mkdir(&files, Some(work), "Song").unwrap();
        let takes = tree::mkdir(&files, Some(song), "Takes").unwrap();
        file(&files, song, "mix.wav", "h1");
        file(&files, takes, "one.wav", "h2");
        file(&files, takes, "two.wav", "");
        file(&files, work, "beside.wav", "h3");
        let reg = LoroDoc::new();
        for d in [
            device("lap", "workstation"),
            device("desk", "workstation"),
            device("nas", "storage-server"),
        ] {
            space::add_device(&reg, &d).unwrap();
        }
        (files, reg, work, song)
    }

    fn shown(files: &LoroDoc, id: TreeID) -> Folder {
        folder(files, &tree::id_string(id)).unwrap()
    }

    fn row(reg: &LoroDoc, f: &Folder, device: &str) -> Row {
        rows(reg, f)
            .into_iter()
            .find(|r| r.device.id == device)
            .unwrap()
    }

    #[test]
    fn the_box_writes_the_folders_path_for_that_device_only() {
        let (files, reg, _, song) = world();
        let f = shown(&files, song);
        assert_eq!(f.path, "Work/Song");
        assert_eq!(row(&reg, &f, "lap").keeps, Keeps::No);

        keep(&reg, "lap", &f.path, true).unwrap();
        assert_eq!(space::active(&reg, "lap"), ["Work/Song"]);
        assert!(space::active(&reg, "desk").is_empty());
        assert_eq!(row(&reg, &f, "lap").keeps, Keeps::Yes);

        // Asked again: nothing is written.
        reg.commit();
        let before = reg.oplog_vv();
        keep(&reg, "lap", &f.path, true).unwrap();
        reg.commit();
        assert_eq!(reg.oplog_vv(), before);

        keep(&reg, "lap", &f.path, false).unwrap();
        assert!(space::active(&reg, "lap").is_empty());
    }

    #[test]
    fn a_folder_kept_with_one_above_it_says_which_and_cannot_be_unticked() {
        let (files, reg, _, song) = world();
        let f = shown(&files, song);
        space::set_active(&reg, "lap", "Work", true).unwrap();
        space::set_active(&reg, "desk", "", true).unwrap();
        let lap = row(&reg, &f, "lap");
        assert_eq!(lap.keeps, Keeps::Above("Work".into()));
        assert!(!lap.keeps.can_change());
        assert_eq!(
            said(&lap, 2, true),
            "0 of 2 files here · fetching · with Work"
        );
        assert_eq!(row(&reg, &f, "desk").keeps, Keeps::Above(String::new()));
        assert_eq!(row(&reg, &f, "nas").keeps, Keeps::Everything);
        // A folder below, or one whose name only starts the same, is none
        // above it.
        space::set_active(&reg, "lap", "Work", false).unwrap();
        for other in ["Work/Song/Takes", "Work/So"] {
            space::set_active(&reg, "lap", other, true).unwrap();
        }
        assert_eq!(row(&reg, &f, "lap").keeps, Keeps::No);
    }

    #[test]
    fn a_folder_in_a_working_copy_is_in_place_there() {
        let (files, reg, work, song) = world();
        working::bind(
            &reg,
            &working::WorkingCopy {
                root: tree::id_string(work),
                device: "desk".into(),
                location: "loc".into(),
                sub: String::new(),
                added: 1,
            },
        )
        .unwrap();
        let f = shown(&files, song);
        assert_eq!(row(&reg, &f, "desk").keeps, Keeps::InPlace);
        assert_eq!(row(&reg, &f, "lap").keeps, Keeps::No);
    }

    #[test]
    fn counts_the_folders_files_a_device_has() {
        let (files, reg, work, song) = world();
        let f = shown(&files, song);
        assert_eq!(f.hashes.len(), 2, "one is still without its bytes");
        space::set_held(&reg, "lap", "h1", Some("local")).unwrap();
        space::set_held(&reg, "lap", "h3", Some("local")).unwrap();
        let some = row(&reg, &f, "lap");
        assert_eq!(some.here, 1, "the file beside the folder is not counted");
        assert_eq!(said(&some, 2, false), "1 of 2 files here");
        assert_eq!(row(&reg, &shown(&files, work), "lap").here, 2);

        keep(&reg, "lap", &f.path, true).unwrap();
        assert_eq!(
            said(&row(&reg, &f, "lap"), 2, false),
            "1 of 2 files here · offline"
        );
        assert_eq!(
            said(&row(&reg, &f, "lap"), 2, true),
            "1 of 2 files here · fetching"
        );
        let full = standing::Status {
            no_room: 10,
            ..Default::default()
        };
        standing::say_queue(&reg, "lap", &full).unwrap();
        assert_eq!(
            said(&row(&reg, &f, "lap"), 2, true),
            "1 of 2 files here · no room for the rest"
        );
        space::set_held(&reg, "lap", "h2", Some("pinned")).unwrap();
        assert_eq!(said(&row(&reg, &f, "lap"), 2, false), "all 2 files here");
        // Nothing there and not kept, or an empty folder: nothing to say.
        assert_eq!(said(&row(&reg, &f, "desk"), 2, true), "");
        assert_eq!(said(&row(&reg, &f, "lap"), 0, true), "");
    }

    #[test]
    fn two_folders_of_one_name_are_told_apart_as_the_listings_do() {
        let (files, _, work, song) = world();
        let twin = tree::mkdir(&files, Some(work), "Song").unwrap();
        let mut paths = [shown(&files, song).path, shown(&files, twin).path];
        paths.sort();
        assert_eq!(paths, ["Work/Song", "Work/Song (2)"]);
    }

    #[test]
    fn a_folder_in_the_trash_is_not_offered() {
        let (files, _, _, song) = world();
        tree::trash(&files, song).unwrap();
        assert_eq!(folder(&files, &tree::id_string(song)), None);
        assert_eq!(folder(&files, ""), None);
    }
}
