//! A folder page's head: one quiet row over the files. How much is in the
//! folder on screen, what is worth knowing about it (badges), the one or two
//! things people do there, and everything rarer behind "…".

use app_shell::gestures::Detent;
use app_shell::ui::{FormFactor, IconView, MenuItem, SheetContent, SheetSpec, Shell, icons, under};
use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc};
use drive_files::{projects as proj, space, space_doc, tree, working};
use loro::{LoroDoc, TreeID};

use crate::browser::{Item, Place, use_nav};
use crate::common::{counted, human, undoable};

pub const STYLE: Asset = asset!("/assets/folder.css");

/// The row over a folder's files. `children` come after the amount: the
/// badges in a `span.fbadges` (it takes the room between), then the buttons.
#[component]
pub fn FolderHead(
    /// What it holds ([`amount`]); empty while that is not known.
    #[props(into)]
    amount: String,
    /// Opens the folder's menu at a point of the window.
    on_menu: Option<EventHandler<(f64, f64)>>,
    children: Element,
) -> Element {
    rsx! {
        div { class: "fhead",
            span { class: "famount", "{amount}" }
            {children}
            if let Some(on_menu) = on_menu {
                button {
                    class: "fmore",
                    title: "More",
                    "aria-label": "More for this folder",
                    "aria-haspopup": "menu",
                    onclick: move |e: MouseEvent| on_menu.call(under(&e, 36.0)),
                    IconView { icon: icons::MORE, size: 18.0 }
                }
            }
        }
    }
}

/// What a folder holds, in words: `2 folders · 5 files, 120 MB`. The size is
/// of its own files: how much is in the folders under it is not known here.
pub fn amount(items: &[Item]) -> String {
    let folders = items.iter().filter(|i| i.dir).count();
    let files = items.len() - folders;
    let bytes: u64 = items.iter().filter(|i| !i.dir).map(|i| i.size).sum();
    let mut said = Vec::new();
    if folders > 0 {
        said.push(counted(folders, "folder"));
    }
    if files > 0 {
        said.push(files_and_size(files, bytes));
    }
    said.join(" · ")
}

/// `523 files, 25.1 GB`: without the size when that is not known.
pub fn files_and_size(files: usize, bytes: u64) -> String {
    let count = counted(files, "file");
    if bytes == 0 {
        count
    } else {
        format!("{count}, {}", human(bytes))
    }
}

/// How much is in a folder of the Drive, under its name.
pub fn inside(things: usize) -> String {
    if things == 0 {
        "Empty".to_string()
    } else {
        counted(things, "item")
    }
}

// ── badges ──────────────────────────────────────────────────────────────

/// Which computer (or disk) a folder's files are on, and whether that is on
/// now (`None`: not known yet).
#[component]
pub fn KeptOn(
    name: String,
    on: Option<bool>,
    /// The folder there, said when pointed at.
    #[props(default)]
    path: String,
) -> Element {
    let dot = match on {
        Some(true) => "fdot on",
        _ => "fdot",
    };
    rsx! {
        span { class: "fbadge", title: "{path}",
            i { class: "{dot}" }
            span {
                "Kept on {name}"
                if on == Some(false) {
                    ", off now"
                }
            }
        }
    }
}

/// The projects a folder is a part of, each the way to it.
#[component]
pub fn InProjects(reg: Doc, folder: crate::projects::AsPart) -> Element {
    let nav = use_nav();
    let of: Vec<proj::Project> = proj::projects(&reg.loro())
        .into_iter()
        .filter(|p| folder.part_of(p).is_some())
        .collect();
    rsx! {
        for p in of {
            button {
                key: "{p.id}",
                class: "fbadge",
                title: "Open the project",
                onclick: {
                    let id = p.id.clone();
                    move |_| nav.go(Place::Project(id.clone()))
                },
                img { src: crate::browser::icon(crate::browser::project_icon(&p.kind)), alt: "" }
                span { "{p.name}" }
            }
        }
    }
}

/// The computers that keep a Drive folder (or one it is inside) as plain
/// files on their disk too, by name.
pub fn working_copies_of(reg: &LoroDoc, files: &LoroDoc, folder: TreeID) -> Vec<String> {
    let copies = working::working_copies(reg);
    if copies.is_empty() {
        return Vec::new();
    }
    let mut up = vec![tree::id_string(folder)];
    let mut at = tree::parent_of(files, folder);
    while let Some(id) = at {
        up.push(tree::id_string(id));
        at = tree::parent_of(files, id);
    }
    let devices = space::devices(reg);
    let mut names: Vec<String> = copies
        .iter()
        .filter(|w| up.contains(&w.root))
        .filter_map(|w| devices.iter().find(|d| d.id == w.device))
        .map(|d| d.name.clone())
        .collect();
    // One computer can keep both a folder and one inside it.
    names.sort();
    names.dedup();
    names
}

// ── the menu ────────────────────────────────────────────────────────────

/// Open `rows` at a point, or as near to it as all of them are in the
/// window.
pub fn open_menu(shell: Shell, at: (f64, f64), rows: Vec<MenuItem>) {
    if rows.is_empty() {
        return;
    }
    let (x, y) = menu_at(at, shell.viewport(), &rows);
    shell.menu(x, y, rows);
}

/// [`open_menu`] for the thing called `name`: a phone's covers the list, so
/// it says what it is about.
pub fn open_menu_of(shell: Shell, name: &str, at: (f64, f64), rows: Vec<MenuItem>) {
    if shell.form() != FormFactor::Phone || rows.is_empty() {
        return open_menu(shell, at, rows);
    }
    shell.open_sheet(SheetSpec {
        title: Some(name.to_string()),
        detent: Detent::Fit,
        detents: vec![Detent::Fit],
        content: SheetContent::Menu(rows),
        on_close: None,
    });
}

/// Where a menu asked for at a point goes: further left or higher when it
/// would run off the window (a size of 0: not measured yet).
fn menu_at((x, y): (f64, f64), (width, height): (f64, f64), rows: &[MenuItem]) -> (f64, f64) {
    let fit = |at: f64, long: f64, room: f64| {
        if room > 0.0 {
            at.min((room - long - 8.0).max(8.0))
        } else {
            at
        }
    };
    // A finger's rows are higher (folder.css); lines and headings are not.
    let row = if width < 1100.0 { 44.0 } else { 32.0 };
    let tall: f64 = rows
        .iter()
        .map(|r| match (&r.action, r.label.is_empty()) {
            (Some(_), _) => row,
            (None, true) => 9.0,
            (None, false) => 24.0,
        })
        .sum();
    // The shell draws a menu 180 to 320 wide, by its longest row.
    let letters = rows.iter().map(|r| r.label.chars().count()).max();
    let wide = (letters.unwrap_or(0) as f64 * 7.5 + 70.0).clamp(180.0, 320.0);
    (fit(x, wide, width), fit(y, tall + 10.0, height))
}

/// Run `f` as the window itself, not as the component calling it: the
/// callbacks it makes (a sheet's content, a message's button) go on working
/// once that component is gone.
pub fn as_window<T>(f: impl FnOnce() -> T) -> T {
    dioxus::core::Runtime::current().in_scope(ScopeId::ROOT, f)
}

/// Groups of rows as one menu, a line between them.
pub fn grouped(groups: impl IntoIterator<Item = Vec<MenuItem>>) -> Vec<MenuItem> {
    let mut rows = Vec::new();
    for group in groups {
        if !group.is_empty() && !rows.is_empty() {
            rows.push(MenuItem::separator());
        }
        rows.extend(group);
    }
    rows
}

// ── a new folder ────────────────────────────────────────────────────────

/// A name as typed, made one a folder or file can have on every computer
/// (`None`: nothing left of it).
pub fn clean_name(typed: &str) -> Option<String> {
    let name = typed.trim().replace(['/', '\\'], "-");
    (!name.is_empty() && name != "." && name != "..").then_some(name)
}

/// "New folder", which becomes the field for its name where it stands.
#[component]
pub fn NewFolder(
    files: Doc,
    cur: Option<TreeID>,
    /// The folder is there.
    #[props(default)]
    on_made: EventHandler<TreeID>,
) -> Element {
    let mut naming = use_signal(|| false);
    let mut name = use_signal(String::new);
    // Enter, or leaving the field with something in it, makes the folder.
    let make = use_callback(move |()| {
        let typed = clean_name(&name.peek());
        name.set(String::new());
        naming.set(false);
        if let Some(n) = typed
            && let Ok(made) = files.edit(|d| tree::mkdir(d, cur, &n))
        {
            on_made.call(made);
        }
    });
    if !naming() {
        return rsx! {
            button { class: "primary ghost fnew", onclick: move |_| naming.set(true), "New folder" }
        };
    }
    rsx! {
        input {
            class: "newfolder",
            "aria-label": "Name of the new folder",
            placeholder: "Name",
            value: "{name}",
            onmounted: move |e: MountedEvent| async move {
                let _ = e.data().set_focus(true).await;
            },
            oninput: move |e| name.set(e.value()),
            onkeydown: move |e: KeyboardEvent| {
                match e.key().to_string().as_str() {
                    "Enter" => make.call(()),
                    "Escape" => {
                        name.set(String::new());
                        naming.set(false);
                    }
                    _ => {}
                }
            },
            onblur: move |_| make.call(()),
        }
    }
}

// ── what search leaves out ──────────────────────────────────────────────

fn leave_out(reg: &Doc, loc: &str, pattern: &str, out: bool) {
    reg.edit(|d| {
        let _ = space::set_ignored(d, loc, pattern, out);
    });
}

/// Whether a folder of a location was left out of search.
pub fn left_out(reg: &LoroDoc, loc: &str, path: &str) -> bool {
    space::ignores(reg, loc).contains(&space::folder_pattern(path))
}

/// Leave a folder of a computer out of search, or take it back in, with an
/// Undo. Nothing on the computer is touched.
pub fn set_searched(shell: Shell, reg: &Doc, loc: &str, path: &str, name: &str, searched: bool) {
    let pattern = space::folder_pattern(path);
    leave_out(reg, loc, &pattern, !searched);
    let words = if searched {
        format!("{name} is in search again")
    } else {
        format!("{name} is left out of search")
    };
    let (reg, loc) = (reg.clone(), loc.to_string());
    undoable(shell, words, move |()| {
        leave_out(&reg, &loc, &pattern, searched);
    });
}

/// The sheet with everything a location leaves out of search.
pub fn open_left_out(shell: Shell, space: String, loc: String) {
    as_window(|| {
        shell.open_sheet(
            SheetSpec::new(move |()| {
                rsx! {
                    LeftOut { space: space.clone(), loc: loc.clone() }
                }
            })
            .title("Left out of search"),
        );
    });
}

/// Folders and files left out of search, each with a way back in, and a
/// field for one more.
#[component]
fn LeftOut(space: String, loc: String) -> Element {
    let reg = use_doc(space_doc(&space));
    let left_out = space::ignores(&reg.loro(), &loc);
    let mut draft = use_signal(String::new);
    let add = use_callback({
        let (reg, loc) = (reg.clone(), loc.clone());
        move |()| {
            let pattern = space::ignore_pattern(&draft.peek());
            if let Some(p) = pattern {
                leave_out(&reg, &loc, &p, true);
                draft.set(String::new());
            }
        }
    });
    rsx! {
        div { class: "leftout",
            for p in left_out {
                div { key: "{p}", class: "sheetrow",
                    span { class: "leftname", "{p.trim_matches('/')}" }
                    button {
                        class: "x",
                        title: "Take back into search",
                        "aria-label": "Take back into search",
                        onclick: {
                            let (reg, loc, p) = (reg.clone(), loc.clone(), p.clone());
                            move |_| leave_out(&reg, &loc, &p, false)
                        },
                        "✕"
                    }
                }
            }
            div { class: "leftadd",
                input {
                    class: "nameinput",
                    "aria-label": "Leave out a folder or file",
                    placeholder: "Name, like Backups or *.log",
                    autocapitalize: "off",
                    value: "{draft}",
                    oninput: move |e| draft.set(e.value()),
                    onkeydown: move |e: KeyboardEvent| {
                        if e.key().to_string() == "Enter" {
                            add.call(());
                        }
                    },
                }
                button { class: "primary", onclick: move |_| add.call(()), "Leave out" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::Src;

    fn item(name: &str, dir: bool, size: u64) -> Item {
        let kinds = drive_spine::kinds::Kinds::load(&LoroDoc::new());
        Item {
            name: name.into(),
            dir,
            size,
            mtime: 0,
            kind: kinds.of_file(name, dir).clone(),
            src: Src::Logical { path: name.into() },
            at: String::new(),
            online: true,
            copies: 0,
            kept: None,
            available: None,
        }
    }

    #[test]
    fn a_folder_says_what_is_in_it_and_no_more() {
        assert_eq!(amount(&[]), "");
        assert_eq!(amount(&[item("Stems", true, 0)]), "1 folder");
        // A folder's size is not known: only its files are weighed.
        let both = [
            item("Stems", true, 4096),
            item("a.wav", false, 80 << 20),
            item("b.wav", false, 40 << 20),
        ];
        assert_eq!(amount(&both), "1 folder · 2 files, 120 MB");
        assert_eq!(amount(&[item("new.txt", false, 0)]), "1 file");
    }

    #[test]
    fn a_folder_says_what_is_in_it() {
        assert_eq!(inside(0), "Empty");
        assert_eq!(inside(1), "1 item");
    }

    #[test]
    fn a_typed_name_fits_every_computer() {
        assert_eq!(clean_name("  Takes "), Some("Takes".into()));
        assert_eq!(clean_name("Mix 1/2"), Some("Mix 1-2".into()));
        for nothing in ["", "   ", ".", ".."] {
            assert_eq!(clean_name(nothing), None);
        }
    }

    #[test]
    fn a_working_copy_counts_for_the_folders_inside_it() {
        let (reg, files) = (LoroDoc::new(), LoroDoc::new());
        let band = tree::mkdir(&files, None, "Band").unwrap();
        let takes = tree::mkdir(&files, Some(band), "Takes").unwrap();
        let other = tree::mkdir(&files, None, "Other").unwrap();
        let device = space::Device {
            id: "d1".into(),
            name: "Studio PC".into(),
            kind: "computer".into(),
            os: "linux".into(),
            roles: Vec::new(),
            approved_by: String::new(),
            added: 1,
        };
        space::add_device(&reg, &device).unwrap();
        // The folder and one inside it, each on its own: one name.
        for (folder, location) in [(band, "l1"), (takes, "l2")] {
            let copy = working::WorkingCopy {
                root: tree::id_string(folder),
                device: "d1".into(),
                location: location.into(),
                sub: String::new(),
                added: 1,
            };
            working::bind(&reg, &copy).unwrap();
        }
        assert_eq!(working_copies_of(&reg, &files, band), ["Studio PC"]);
        assert_eq!(working_copies_of(&reg, &files, takes), ["Studio PC"]);
        assert!(working_copies_of(&reg, &files, other).is_empty());
    }

    #[test]
    fn a_menu_stays_inside_the_window() {
        let rows = [
            MenuItem::note("Open"),
            MenuItem::separator(),
            MenuItem::note("A project with a rather long name of its own"),
        ];
        let window = (1400.0, 900.0);
        assert_eq!(menu_at((200.0, 100.0), window, &rows), (200.0, 100.0));
        let (x, y) = menu_at((1390.0, 890.0), window, &rows);
        assert_eq!(x, 1400.0 - 320.0 - 8.0);
        assert!(y < 850.0 && y > 700.0, "{y}");
        // A window lower than the menu: from its top. No size yet: as asked.
        assert_eq!(menu_at((20.0, 90.0), (1400.0, 40.0), &rows).1, 8.0);
        assert_eq!(menu_at((20.0, 90.0), (0.0, 0.0), &rows), (20.0, 90.0));
    }
}
