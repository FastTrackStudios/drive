//! What can be done with a file or folder, as a menu: on the thing itself
//! (a right click, a long press), and behind "…" where it is shown alone.
//! Only what works today is offered. What takes something away has an Undo.

use app_shell::gestures::Detent;
use app_shell::ui::{
    FormFactor, Icon, IconView, MenuItem, SheetSpec, Shell, icons, under, use_shell,
};
use dioxus::prelude::*;
use drive_dioxus::tags::{TagsPanel, Thing};
use drive_dioxus::{Doc, use_doc, use_drive};
use drive_files::adopt::{self, Adoption};
use drive_files::{files_doc, projects as proj, space, space_doc, tree};
use drive_spine::tags::Target;
use loro::{LoroDoc, TreeID};

use crate::browser::{
    Item, Nav, Place, Src, app_label, file_url, folder_place, safe_href, use_nav,
};
use crate::common::undoable;
use crate::folder::{
    as_window, clean_name, grouped, left_out, open_left_out, open_menu_of, set_searched,
};
use crate::nav::At;
use crate::projects::{AsPart, part_rows};

const DOWNLOAD: Icon = Icon(&[
    "M12 15V3",
    "M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4",
    "m7 10 5 5 5-5",
]);
const BESIDE: Icon = Icon(&[
    "M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2Z",
    "M12 3v18",
]);
const COPY: Icon = Icon(&[
    "M10 8h10a2 2 0 0 1 2 2v10a2 2 0 0 1 -2 2h-10a2 2 0 0 1 -2 -2v-10a2 2 0 0 1 2 -2Z",
    "M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2",
]);
const PENCIL: Icon = Icon(&[
    "M21.174 6.812a1 1 0 0 0-3.986-3.987L3.842 16.174a2 2 0 0 0-.5.83l-1.321 4.352a.5.5 0 0 0 .623.622l4.353-1.32a2 2 0 0 0 .83-.497z",
    "m15 5 4 4",
]);
const TRASH: Icon = Icon(&[
    "M10 11v6",
    "M14 11v6",
    "M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6",
    "M3 6h18",
    "M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2",
]);
const BACK: Icon = Icon(&[
    "M9 14 4 9l5-5",
    "M4 9h10.5a5.5 5.5 0 0 1 5.5 5.5a5.5 5.5 0 0 1-5.5 5.5H11",
]);
const NO_SEARCH: Icon = Icon(&[
    "m13.5 8.5-5 5",
    "m8.5 8.5 5 5",
    "M3 11a8 8 0 1 0 16 0a8 8 0 1 0 -16 0",
    "m21 21-4.3-4.3",
]);

/// A row that does something. It is the window's: the page it is about can
/// be left while the menu is still up.
fn row(label: impl Into<String>, icon: Icon, mut does: impl FnMut() + 'static) -> MenuItem {
    let call: Callback<()> = as_window(move || Callback::new(move |()| does()));
    MenuItem::call(label, call).icon(icon)
}

/// What the menus act with: the window, the tab, and the documents.
#[derive(Clone)]
pub struct Hands {
    shell: Shell,
    nav: Nav,
    /// The space of the items on screen.
    space: String,
    sender: crate::send::Sender,
    files: Doc,
    reg: Doc,
}

/// Call it where the menus' items are listed.
pub fn use_hands(space: &str) -> Hands {
    let own = use_drive().org.clone();
    Hands {
        shell: use_shell(),
        nav: use_nav(),
        space: space.to_string(),
        sender: crate::send::use_sender(space),
        files: use_doc(files_doc(&own)),
        reg: use_doc(space_doc(space)),
    }
}

impl Hands {
    /// Whether the things on screen are this org's to change, not those of
    /// a project another org shares with it.
    fn ours(&self) -> bool {
        self.nav.within.peek().is_none()
    }

    /// What can be done with an item of a list.
    pub fn item_rows(&self, item: &Item) -> Vec<MenuItem> {
        let mut first = self.opening(item);
        if !self.nav.picked.peek().choosing() {
            let (nav, item) = (self.nav, item.clone());
            first.push(row("Select", icons::CHECK, move || {
                crate::select::choose(nav, Some(&item));
            }));
        }
        // Beside the list in a window; a phone asks for them.
        if self.shell.form() == FormFactor::Phone {
            let (mut nav, item) = (self.nav, item.clone());
            first.push(row("Details", crate::look::INFO, move || {
                crate::select::pick_one(nav, &item);
                nav.info.set(true);
            }));
        }
        grouped([
            first,
            self.taking(item),
            self.sorting(item),
            self.changing(item),
        ])
    }

    /// The menu on an item of a list.
    pub fn item_menu(&self, item: &Item, at: (f64, f64)) {
        open_menu_of(self.shell, &item.name, at, self.item_rows(item));
    }

    /// The menu of the Drive folder on screen.
    pub fn drive_folder_menu(&self, folder: &Item, at: (f64, f64)) {
        let rows = grouped([
            self.sender.menu_row(folder).into_iter().collect(),
            self.sorting(folder),
            self.changing(folder),
        ]);
        open_menu_of(self.shell, &folder.name, at, rows);
    }

    /// The menu of the folder of a location on screen.
    pub fn location_menu(&self, loc: &str, path: &str, name: &str, at: (f64, f64)) {
        let mut rows = Vec::new();
        if self.ours() {
            let offer = crate::send::Offer::folder(&self.space, loc, path, name);
            rows.push(self.sender.offer_row(offer));
            if path.trim_matches('/').is_empty() {
                let (shell, space) = (self.shell, self.space.clone());
                let loc = loc.to_string();
                rows.push(row("Left out of search…", NO_SEARCH, move || {
                    open_left_out(shell, space.clone(), loc.clone());
                }));
            } else {
                rows.push(self.search_row(loc, path, name));
            }
        }
        rows.push(self.copy_path(on_disk(&self.reg.peek(), loc, path)));
        let rows = grouped([rows, self.project_rows(&AsPart::new(loc, path, name))]);
        open_menu_of(self.shell, name, at, rows);
    }

    fn opening(&self, item: &Item) -> Vec<MenuItem> {
        let (shell, nav) = (self.shell, self.nav);
        if let Some(place) = folder_place(item) {
            let (there, name) = (place.clone(), item.name.clone());
            let another = move |open: fn(Shell, At, &str)| {
                let within = nav.within.peek().clone();
                let place = there.clone();
                open(shell, At { place, within }, &name);
            };
            let mut rows = vec![
                row("Open", icons::FOLDER, move || nav.go(place.clone())),
                row("Open in new tab", icons::PLUS, {
                    let another = another.clone();
                    move || another(crate::shell::open_tab)
                }),
            ];
            if shell.form() != FormFactor::Phone {
                rows.push(row("Open beside this", BESIDE, move || {
                    another(crate::shell::open_beside);
                }));
            }
            return rows;
        }
        if crate::look::lookable(item) {
            let item = item.clone();
            return vec![row("Open", icons::MAXIMIZE, move || {
                crate::look::open(nav, item.clone());
            })];
        }
        let page = match &item.src {
            Src::Doc { id, .. } => item.kind.link(id).and_then(safe_href),
            _ => None,
        };
        let Some(href) = page else { return Vec::new() };
        let label = format!("Open in {}", app_label(&item.kind.app));
        vec![row(label, icons::EXTERNAL, move || {
            drive_dioxus::env::go(&absolute(&href));
        })]
    }

    /// Having it elsewhere: the file, where it is on disk.
    fn taking(&self, item: &Item) -> Vec<MenuItem> {
        let mut rows = Vec::new();
        if let Some(url) = file_url(item, &self.space) {
            let name = item.name.clone();
            let shell = self.shell;
            let what = if cfg!(feature = "mobile") {
                "Send a copy"
            } else {
                "Download"
            };
            rows.push(row(what, DOWNLOAD, move || download(shell, &url, &name)));
        }
        rows.extend(self.sender.menu_row(item));
        match &item.src {
            Src::Index { location, path, .. } => {
                rows.push(self.copy_path(on_disk(&self.reg.peek(), location, path)));
            }
            Src::Browse { root, path, .. } => rows.push(self.copy_path(joined(root, path))),
            _ => {}
        }
        rows
    }

    /// The row that copies where something is on its computer.
    pub fn copy_path(&self, path: String) -> MenuItem {
        let shell = self.shell;
        row("Copy path", COPY, move || copy(shell, &path, "Path copied"))
    }

    /// Finding it again: its tags, its projects, whether search has it.
    fn sorting(&self, item: &Item) -> Vec<MenuItem> {
        if !self.ours() || self.trashed(item) {
            return Vec::new();
        }
        let mut rows = Vec::new();
        if let Some(target) = crate::tags::target_of(item) {
            let hands = self.clone();
            rows.push(row("Tags…", icons::TAG, move || {
                hands.open_tags(target.clone());
            }));
        }
        if !item.dir {
            return rows;
        }
        match &item.src {
            Src::Index { location, path, .. } => {
                rows.push(self.search_row(location, path, &item.name));
                rows.extend(self.project_rows(&AsPart::new(location, path, &item.name)));
            }
            Src::Tree { id, .. } => {
                if let Some(id) = tree::parse_id(id) {
                    let path = tree::path_of(&self.files.peek(), id);
                    rows.extend(self.project_rows(&AsPart::new(proj::TREE, &path, &item.name)));
                }
            }
            _ => {}
        }
        rows
    }

    fn project_rows(&self, folder: &AsPart) -> Vec<MenuItem> {
        if self.ours() {
            part_rows(self.shell, &self.space, &self.reg, folder)
        } else {
            Vec::new()
        }
    }

    fn search_row(&self, loc: &str, path: &str, name: &str) -> MenuItem {
        let out = left_out(&self.reg.peek(), loc, path);
        let (label, icon) = if out {
            ("Include in search", icons::SEARCH)
        } else {
            ("Leave out of search", NO_SEARCH)
        };
        let (shell, reg) = (self.shell, self.reg.clone());
        let (loc, path, name) = (loc.to_string(), path.to_string(), name.to_string());
        row(label, icon, move || {
            set_searched(shell, &reg, &loc, &path, &name, out);
        })
    }

    /// Whether it is in the Drive's trash (or is the trash).
    fn trashed(&self, item: &Item) -> bool {
        tree_id(item).is_some_and(|id| tree::in_trash(&self.files.peek(), id))
    }

    /// Changing a file or folder of the Drive itself.
    fn changing(&self, item: &Item) -> Vec<MenuItem> {
        let Some(id) = tree_id(item).filter(|_| self.ours()) else {
            return Vec::new();
        };
        let files = self.files.peek();
        if tree::in_trash(&files, id) {
            // The trash itself stays where it is.
            if tree::parent_of(&files, id).is_none() {
                return Vec::new();
            }
            let hands = self.clone();
            return vec![row("Take out of the trash", BACK, move || {
                hands.take_out(id);
            })];
        }
        // A folder that leads to one kept on a computer: that one is found
        // by this folder's name.
        let adoptions = adopt::adoptions(&self.reg.peek());
        let path = tree::path_of(&files, id);
        if matches!(adopt::place(&adoptions, &path), adopt::Place::Above) {
            return Vec::new();
        }
        let (naming, moving, trashing) = (self.clone(), self.clone(), self.clone());
        let (name, dir) = (item.name.clone(), item.dir);
        vec![
            row("Rename…", PENCIL, move || {
                naming.open_rename(id, name.clone(), dir);
            }),
            row("Move to…", crate::move_to::MOVE, move || {
                crate::move_to::ask(moving.shell, moving.nav, moving.space.clone(), vec![id]);
            }),
            row("Move to trash", TRASH, move || trashing.trash(id)).danger(),
        ]
    }

    fn open_tags(&self, target: Target) {
        let (nav, space) = (self.nav, self.space.clone());
        as_window(|| {
            self.shell.open_sheet(
                SheetSpec::new(move |()| {
                    rsx! {
                        crate::mobile::WithTab { nav,
                            TagSheet { space: space.clone(), target: target.clone() }
                        }
                    }
                })
                .title("Tags"),
            );
        });
    }

    fn open_rename(&self, id: TreeID, name: String, dir: bool) {
        let (nav, space) = (self.nav, self.space.clone());
        as_window(|| {
            self.shell.open_sheet(
                SheetSpec::new(move |()| {
                    rsx! {
                        RenameForm { nav, space: space.clone(), id, name: name.clone(), dir }
                    }
                })
                .title("Rename")
                .detents(Detent::Fit, &[Detent::Fit]),
            );
        });
    }

    /// Put it in the trash. An open page of it goes to the folder it was in.
    fn trash(&self, id: TreeID) {
        let (from, was) = {
            let files = self.files.peek();
            let name = tree::entry(&files, id).map(|e| e.name);
            (tree::parent_of(&files, id), name.unwrap_or_default())
        };
        let gone = self.files.edit(|d| tree::trash_all(d, &[id]));
        let gone = gone.unwrap_or_default();
        if gone.is_empty() {
            self.shell.toast(format!("{was} could not be moved"));
            return;
        }
        let mut nav = self.nav;
        let me = tree::id_string(id);
        let picked = nav
            .selected
            .peek()
            .as_ref()
            .is_some_and(|i| matches!(&i.src, Src::Tree { id, .. } if *id == me));
        if picked {
            nav.preview.set(false);
            nav.selected.set(None);
        }
        let on_it = matches!(&*nav.place.peek(), Place::Drive(Some(f)) if *f == me);
        if on_it {
            nav.go(Place::Drive(from.map(tree::id_string)));
        }
        let files = self.files.clone();
        undoable(self.shell, format!("{was} is in the trash"), move |()| {
            files.edit(|d| {
                let _ = tree::untrash(d, &gone);
            });
        });
    }

    /// Out of the trash, to the top of the Drive.
    fn take_out(&self, id: TreeID) {
        let name = self.files.edit(|d| {
            let name = tree::entry(d, id)?.name;
            tree::rename(d, id, None, &name).ok()?;
            Some(name)
        });
        if let Some(name) = name {
            self.shell.toast(format!("{name} is back in Drive"));
        }
    }
}

fn tree_id(item: &Item) -> Option<TreeID> {
    match &item.src {
        Src::Tree { id, .. } => tree::parse_id(id),
        _ => None,
    }
}

/// A folder of a computer and a path in it, as that computer writes it.
pub(crate) fn joined(root: &str, path: &str) -> String {
    let path = path.trim_matches('/');
    if path.is_empty() {
        return root.to_string();
    }
    if root.contains('\\') {
        let path = path.replace('/', "\\");
        return format!("{}\\{path}", root.trim_end_matches('\\'));
    }
    format!("{}/{path}", root.trim_end_matches('/'))
}

/// Where a location's file is on its computer.
fn on_disk(reg: &LoroDoc, loc: &str, path: &str) -> String {
    let root = space::locations(reg)
        .into_iter()
        .find(|l| l.id == loc)
        .map(|l| l.path);
    joined(&root.unwrap_or_default(), path)
}

/// The app's own addresses in full, as another program needs them.
fn absolute(url: &str) -> String {
    if url.starts_with('/') {
        format!("{}{url}", crate::host::origin())
    } else {
        url.to_string()
    }
}

fn copy(shell: Shell, text: &str, done: &str) {
    shell.toast(if crate::host::copy_text(text) {
        done
    } else {
        "That could not be copied"
    });
}

/// Save a file from the node: the phone's share sheet.
#[cfg(feature = "mobile")]
fn download(shell: Shell, url: &str, name: &str) {
    shell.toast("Getting the file…");
    let (url, name) = (url.to_string(), name.to_string());
    drive_dioxus::auth::spawn_forever(async move {
        if let Err(why) = crate::host::share_file(&url, &name).await {
            shell.toast(why);
        }
    });
}

/// Save a file from the node: into the Downloads folder.
#[cfg(feature = "native")]
fn download(shell: Shell, url: &str, name: &str) {
    shell.toast("Getting the file…");
    let (url, name) = (url.to_string(), name.to_string());
    drive_dioxus::auth::spawn_forever(async move {
        shell.toast(crate::look::downloaded(&url, &name).await);
    });
}

/// Save a file from the node: the browser's download.
#[cfg(not(any(feature = "mobile", feature = "native")))]
fn download(_: Shell, url: &str, name: &str) {
    if let (Ok(url), Ok(name)) = (serde_json::to_string(url), serde_json::to_string(name)) {
        crate::host::eval(&format!(
            "const a = document.createElement('a'); a.href = {url}; a.download = {name}; document.body.append(a); a.click(); a.remove();"
        ));
    }
}

/// "…" beside a thing shown alone (its details): its menu, for a finger
/// that has no right click.
#[component]
pub fn ItemMore(space: String, item: Item) -> Element {
    let hands = use_hands(&space);
    rsx! {
        button {
            class: "primary ghost imore",
            title: "More",
            "aria-label": "More for {item.name}",
            "aria-haspopup": "menu",
            onclick: move |e: MouseEvent| hands.item_menu(&item, under(&e, 36.0)),
            IconView { icon: icons::MORE, size: 18.0 }
        }
    }
}

/// A thing's tags in a sheet, closed once one is followed to its page.
#[component]
fn TagSheet(space: String, target: Target) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let from = use_hook(|| nav.place.peek().clone());
    use_effect(move || {
        let left = *nav.place.read() != from;
        if left {
            shell.close_top_sheet();
        }
    });
    rsx! {
        div { class: "tagsheet",
            TagsPanel {
                target: Thing::in_org(space, target),
                on_open: move |id: String| nav.go(Place::Tag(id)),
                fields: true,
            }
        }
    }
}

// ── another name ────────────────────────────────────────────────────────

/// Whether something else in its folder has that name. At the top of the
/// Drive the trash's name is kept for the trash, there yet or not.
/// A folder kept on a computer has its name at its place too.
fn taken(files: &LoroDoc, adoptions: &[Adoption], id: TreeID, name: &str) -> bool {
    let within = tree::parent_of(files, id);
    let trash = within.is_none() && name == tree::TRASH;
    let at = within.map(|f| tree::path_of(files, f)).unwrap_or_default();
    let kept = adopt::names_in(adoptions, &at);
    // (A folder on the way to one shares the name with that one's.)
    let own = tree::entry(files, id).is_some_and(|e| e.name == name);
    let kept = !own && kept.iter().any(|(n, _)| n == name);
    trash || kept || tree::lookup(files, within, name).is_some_and(|e| e.id != id)
}

/// Give a file or folder of the Drive another name. The projects a folder is
/// part of go with it.
fn rename(files: &Doc, reg: &Doc, id: TreeID, name: &str) {
    let (was, now) = files.edit(|d| {
        let was = tree::path_of(d, id);
        let _ = tree::rename(d, id, tree::parent_of(d, id), name);
        (was, tree::path_of(d, id))
    });
    if was != now {
        reg.edit(|d| {
            let _ = proj::follow_in_tree(d, &was, &now);
        });
    }
}

/// How much of a name is picked when it is changed, as a browser counts:
/// a folder's whole, a file's up to its extension.
fn stem_len(name: &str, dir: bool) -> usize {
    let stem = match name.rsplit_once('.') {
        Some((stem, _)) if !dir && !stem.is_empty() => stem,
        _ => name,
    };
    stem.encode_utf16().count()
}

#[component]
fn RenameForm(nav: Nav, space: String, id: TreeID, name: String, dir: bool) -> Element {
    let shell = use_shell();
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let mut typed = use_signal(|| name.clone());
    let clean = clean_name(&typed.read());
    let in_use = clean
        .as_deref()
        .is_some_and(|n| taken(&files.loro(), &adopt::adoptions(&reg.loro()), id, n));
    let save = use_callback(move |()| {
        let Some(n) = clean_name(&typed.peek()) else {
            return;
        };
        if !taken(&files.peek(), &adopt::adoptions(&reg.peek()), id, &n) {
            shell.close_top_sheet();
            rename(&files, &reg, id, &n);
            // Its details, if they are on screen, say the new name.
            let mut selected = nav.selected;
            let shown = selected.peek().clone();
            if let Some(shown) = shown.filter(|i| tree_id(i) == Some(id)) {
                selected.set(Some(Item { name: n, ..shown }));
            }
        }
    });
    let stem = stem_len(&name, dir);
    rsx! {
        div { class: "nameform renaming",
            input {
                class: "nameinput",
                "aria-label": "New name",
                "aria-invalid": in_use,
                autocapitalize: "off",
                spellcheck: false,
                value: "{typed}",
                onmounted: move |e: MountedEvent| async move {
                    let _ = e.data().set_focus(true).await;
                    crate::host::eval(&format!(
                        "document.querySelector('.renaming .nameinput')?.setSelectionRange(0, {stem})"
                    ));
                },
                oninput: move |e| typed.set(e.value()),
                onkeydown: move |e: KeyboardEvent| {
                    if e.key().to_string() == "Enter" {
                        save.call(());
                    }
                },
            }
            button {
                class: "primary wide",
                disabled: clean.is_none() || in_use,
                onclick: move |_| save.call(()),
                if in_use { "That name is taken" } else { "Rename" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_reads_as_its_computer_writes_it() {
        assert_eq!(joined("/srv/music", "Band/a.wav"), "/srv/music/Band/a.wav");
        assert_eq!(joined("/", "etc"), "/etc");
        assert_eq!(joined("/srv/music/", ""), "/srv/music/");
        assert_eq!(joined("D:\\Audio", "Band/a.wav"), "D:\\Audio\\Band\\a.wav");
    }

    #[test]
    fn a_files_ending_is_kept_when_its_name_is_typed_over() {
        assert_eq!(stem_len("Take 2.wav", false), 6);
        assert_eq!(stem_len("Mix v1.2", true), 8);
        assert_eq!(stem_len(".hidden", false), 7);
        assert_eq!(stem_len("README", false), 6);
        // Counted as a browser does: an emoji is two.
        assert_eq!(stem_len("🥁.wav", false), 2);
    }

    #[test]
    fn a_name_is_taken_only_by_another() {
        let d = LoroDoc::new();
        let a = tree::mkdir(&d, None, "Takes").unwrap();
        let b = tree::mkdir(&d, None, "Mixes").unwrap();
        assert!(taken(&d, &[], b, "Takes"));
        assert!(!taken(&d, &[], a, "Takes"));
        let inside = tree::mkdir(&d, Some(a), "Takes").unwrap();
        assert!(!taken(&d, &[], inside, "Mixes"));
        // A folder called that at the top would be the trash.
        assert!(taken(&d, &[], a, "Trash"));
        assert!(!taken(&d, &[], inside, "Trash"));
        // One kept on a computer is shown there, and hides what is called so.
        let kept = [Adoption {
            at: "Takes/Old".into(),
            location: "l1".into(),
            sub: String::new(),
            by: "d1".into(),
            added: 1,
        }];
        assert!(taken(&d, &kept, inside, "Old"));
        assert!(!taken(&d, &kept, b, "Old"));
        assert!(!taken(&d, &kept, a, "Takes"));
    }
}
