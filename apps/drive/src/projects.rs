//! A project's own page: its folders (on whichever computers have them;
//! nobody needs the whole set), what is newest in them, its documents, what
//! is said about it, and who else sees it. The page of all of them is
//! [`crate::project_list`].

use std::rc::Rc;

use app_shell::ui::{FormFactor, Icon, IconView, MenuItem, SheetSpec, Shell, icons, use_shell};
use dioxus::prelude::*;
use drive_dioxus::comments::{CommentsPanel, ago};
use drive_dioxus::tags::{TagsPanel, Thing};
use drive_dioxus::{Doc, DocInfo, doc_name, use_doc, use_docs};
use drive_files::projects::{self as proj, Part};
use drive_files::{space_doc, tree};
use drive_spine::comments::Target as Commented;
use drive_spine::kinds::Kinds;
use drive_spine::tags::Target as Tagged;
use loro::LoroDoc;
use serde::Deserialize;

use crate::browser::{
    Item, Items, KindIcon, Src, app_label, icon, project_icon, sidecar_url, use_nav,
};
use crate::common::{Nothing, Waiting, ask, human, undoable};
use crate::folder::as_window;
use crate::nav::{Nav, Place};
use crate::newest::{Sources, use_newest, use_sources};
use crate::project_list::{
    Holder, Holders, KINDS, Reachable, Spot, kind_label, part_name, reach, use_lost,
};

const PENCIL: Icon = Icon(&["M12 20h9", "M16.5 3.5a2.12 2.12 0 0 1 3 3L7 19l-4 1 1-4z"]);

/// How many of its newest files a project's page shows.
const NEWEST: usize = 8;

#[component]
pub fn ProjectView(space: String, id: String) -> Element {
    let nav = use_nav();
    let from = use_sources(&space);
    let lost = use_lost();
    let found = proj::projects(&from.reg.loro())
        .into_iter()
        .find(|p| p.id == id);
    if let Some(project) = found {
        return rsx! {
            ProjectPage { key: "{project.id}", from, project }
        };
    }
    rsx! {
        div { class: "pane wide",
            if from.reg.synced() {
                Nothing { icon: "Package", words: "This project is gone",
                    button {
                        class: "primary ghost",
                        onclick: move |_| nav.go(Place::Projects),
                        "All projects"
                    }
                }
            } else if lost {
                Nothing { icon: "Package", words: "Offline" }
            } else {
                Waiting {}
            }
        }
    }
}

/// What a project's page holds. A window shows it all, one under the other;
/// a phone, one at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Files,
    New,
    Comments,
    Share,
    Details,
}

impl Section {
    const EACH: [Section; 5] = [
        Section::Files,
        Section::New,
        Section::Comments,
        Section::Share,
        Section::Details,
    ];

    fn name(self) -> &'static str {
        match self {
            Section::Files => "Files",
            Section::New => "New",
            Section::Comments => "Comments",
            Section::Share => "Share",
            Section::Details => "Details",
        }
    }
}

#[component]
fn ProjectPage(from: Sources, project: proj::Project) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let orgs = use_orgs();
    let docs = use_docs(format!("{}/", from.space));
    let (space, reg, p) = (from.space.clone(), from.reg.clone(), project);
    // Another org's project is looked at, not changed, unless this person
    // is in that org too.
    let visiting = (nav.within)().is_some();
    let mine = !visiting || orgs.contains(&space);
    let holders = Holders::of(&reg);
    let spots = holders.spots(&p.parts, &space);
    let reachable = reach(&p.parts, &spots);
    let newest = use_newest(&from, holders.folders(&p.parts, &space, true), NEWEST);
    // Another org's are not told to a visitor: no room is kept for them.
    let looking = mine && newest.is_none() && !p.parts.is_empty();
    let newest = newest.unwrap_or_default();
    let kinds = Kinds::load(&from.spine.loro());
    let documents: Vec<Item> = p
        .docs
        .iter()
        .map(|d| {
            // Listed with the org before it when that is another one's.
            let listed = |x: &DocInfo| x.id == *d || x.id == format!("{space}/{d}");
            doc_item(d, docs().into_iter().find(listed), &kinds)
        })
        .collect();
    let others: Vec<String> = orgs.into_iter().filter(|o| *o != space).collect();
    let phone = shell.form() == FormFactor::Phone;
    let mut section = use_signal(|| Section::Files);
    let shows = move |s: Section| !phone || section() == s;
    // The newest picture in it is its cover.
    let cover = newest
        .iter()
        .find(|i| phone && crate::items::is_picture(i))
        .and_then(|i| sidecar_url(i, &space, drive_sidecars::Kind::Thumb1024));
    let delete = {
        let (reg, id, name) = (reg.clone(), p.id.clone(), p.name.clone());
        move |_: MouseEvent| {
            let Some(taken) = reg.edit(|d| proj::take_project(d, &id)) else {
                shell.toast(format!("{name} could not be deleted"));
                return;
            };
            let (reg, at) = (reg.clone(), nav.at());
            nav.go(Place::Projects);
            undoable(
                shell,
                format!("{name} is deleted. Its files stay."),
                move |()| {
                    put_back(&reg, &taken);
                    // Back to its page, unless they have gone elsewhere.
                    if *nav.place.peek() == Place::Projects {
                        match &at.within {
                            Some(org) => nav.go_in(org, at.place.clone()),
                            None => nav.go_home(at.place.clone()),
                        }
                    }
                },
            );
        }
    };
    rsx! {
        div { class: "pane wide project",
            div { class: "projhead",
                if cover.is_some() {
                    KindIcon { class: "cover", icon: icon(project_icon(&p.kind)), thumb: cover }
                } else {
                    img { src: icon(project_icon(&p.kind)), alt: "", draggable: false }
                }
                div { class: "pmain",
                    Name { reg: reg.clone(), id: p.id.clone(), name: p.name.clone(), mine }
                    div { class: "projfacts",
                        if mine {
                            KindPick { reg: reg.clone(), id: p.id.clone(), kind: p.kind.clone() }
                        } else {
                            span { class: "s1", "{kind_label(&p.kind)}" }
                        }
                        if visiting {
                            span { class: "s1", "From {space}" }
                        }
                        Reachable { reach: reachable }
                    }
                }
            }
            if phone {
                div { class: "seg projtabs", role: "tablist",
                    for s in Section::EACH {
                        button {
                            key: "{s.name()}",
                            class: if section() == s { "on" } else { "" },
                            role: "tab",
                            "aria-selected": section() == s,
                            onclick: move |_| section.set(s),
                            "{s.name()}"
                        }
                    }
                }
            }
            if shows(Section::New) {
                crate::history::SinceHere { space: space.clone(), project: p.id.clone() }
            }
            if shows(Section::Files) {
                if !phone {
                    h2 { class: "sec", "Folders" }
                }
                if p.parts.is_empty() {
                    NoFolders { places: holders.places(), mine }
                }
                div { class: "parts",
                    for (part , spot) in p.parts.iter().cloned().zip(spots) {
                        PartRow {
                            key: "{part.id}",
                            from: from.clone(),
                            project: p.id.clone(),
                            called: p.name.clone(),
                            part,
                            spot,
                            mine,
                        }
                    }
                }
            }
            if shows(Section::New) {
                if looking || !newest.is_empty() {
                    if !phone {
                        h2 { class: "sec", "Newest files" }
                    }
                    if looking {
                        Waiting { rows: 3 }
                    } else {
                        NewestFiles { items: newest, space: space.clone() }
                    }
                } else if phone {
                    Nothing { icon: "Folder", words: "Nothing new" }
                }
            }
            if shows(Section::Files) && !documents.is_empty() {
                h2 { class: "sec", "Documents" }
                Items { items: documents, show_at: true, empty: "", loading: false }
            }
            if shows(Section::Details) {
                h2 { class: "sec", "Tags" }
                TagsPanel {
                    target: Thing::in_org(&space, Tagged::Project(p.id.clone())),
                    on_open: move |id: String| nav.go(Place::Tag(id)),
                    fields: true,
                }
            }
            if shows(Section::Comments) {
                div { class: "projsec",
                    CommentsPanel { target: Commented::Project(p.id.clone()), space: space.clone() }
                }
            }
            if shows(Section::Share) {
                if mine {
                    SharedWith {
                        reg: reg.clone(),
                        project: p.id.clone(),
                        orgs: others,
                        with: p.shared_with.clone(),
                    }
                }
                if mine {
                    crate::review::ReviewList { space: space.clone(), project: p.id.clone() }
                    h2 { class: "sec", "Links" }
                    crate::links::ProjectLinks { space: space.clone(), project: p.id.clone() }
                }
            }
            if mine && shows(Section::Details) {
                button { class: "primary ghost projdelete", onclick: delete, "Delete project" }
            }
        }
    }
}

/// The orgs this person is in (none known while the node is asked).
fn use_orgs() -> Vec<String> {
    #[derive(Default, Deserialize)]
    struct Orgs {
        orgs: Vec<String>,
    }
    let orgs = use_resource(|| async {
        ask::<Orgs>("/orgs".to_string())
            .await
            .unwrap_or_default()
            .orgs
    });
    orgs().unwrap_or_default()
}

/// Undo a taking out.
fn put_back(reg: &Doc, taken: &proj::Taken) {
    reg.edit(|d| {
        let _ = proj::put_back(d, taken);
    });
}

/// An app's document, as an item of a list: with its size, its people and
/// its title when the node lists it.
pub fn doc_item(id: &str, listed: Option<DocInfo>, kinds: &Kinds) -> Item {
    let kind = kinds.of_doc(id).clone();
    let info = listed.unwrap_or_else(|| DocInfo {
        id: id.to_string(),
        ..DocInfo::default()
    });
    Item {
        name: doc_name(Some(&kind), &info),
        dir: false,
        size: info.bytes,
        mtime: 0,
        at: app_label(&kind.app),
        online: true,
        copies: 1,
        kept: None,
        available: None,
        src: Src::Doc {
            id: id.to_string(),
            peers: info.peers,
        },
        kind,
    }
}

// ── what it is ──────────────────────────────────────────────────────────

/// The project's name, all of it; a press turns it into a field.
#[component]
fn Name(reg: Doc, id: String, name: String, mine: bool) -> Element {
    let mut draft = use_signal(|| None::<String>);
    let was = name.clone();
    let save = use_callback(move |()| {
        // Enter closes the field, which then also loses the focus.
        let Some(new) = draft.peek().clone() else {
            return;
        };
        draft.set(None);
        let new = new.trim();
        if !new.is_empty() && new != was {
            reg.edit(|d| {
                let _ = proj::rename_project(d, &id, new);
            });
        }
    });
    if let Some(value) = draft() {
        return rsx! {
            input {
                class: "pname",
                "aria-label": "The project's name",
                value: "{value}",
                onmounted: move |e: MountedEvent| async move {
                    let _ = e.data().set_focus(true).await;
                },
                oninput: move |e: FormEvent| draft.set(Some(e.value())),
                onblur: move |_| save.call(()),
                onkeydown: move |e: KeyboardEvent| match e.key().to_string().as_str() {
                    // Part of writing a word, in an input method.
                    _ if e.is_composing() => {}
                    "Enter" => save.call(()),
                    "Escape" => draft.set(None),
                    _ => {}
                },
            }
        };
    }
    if !mine {
        return rsx! {
            h1 { class: "pname", "{name}" }
        };
    }
    let now = name.clone();
    rsx! {
        h1 { class: "pname",
            button { title: "Rename", onclick: move |_| draft.set(Some(now.clone())),
                span { "{name}" }
                IconView { icon: PENCIL, size: 16.0 }
            }
        }
    }
}

/// What it is: one of the kinds Drive knows, or the one an app gave it.
#[component]
fn KindPick(reg: Doc, id: String, kind: String) -> Element {
    let known = KINDS.iter().any(|(k, _)| *k == kind);
    rsx! {
        select {
            "aria-label": "What it is",
            onchange: move |e: FormEvent| {
                let v = e.value();
                reg.edit(|d| {
                    if let Ok(m) = d.get_map("projects").ensure_mergeable_map(&id) {
                        let _ = m.insert("kind", v.as_str());
                    }
                });
            },
            for (k , label) in KINDS {
                option { key: "{k}", value: "{k}", selected: kind == k, "{label}" }
            }
            if !known {
                option { value: "{kind}", selected: true, "{kind_label(&kind)}" }
            }
        }
    }
}

// ── its folders ─────────────────────────────────────────────────────────

/// A project with nothing in it: the way to the folders it could have.
#[component]
fn NoFolders(places: Vec<(String, Place)>, mine: bool) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    rsx! {
        Nothing { icon: "Folder", words: "No folders in it yet",
            if mine && !places.is_empty() {
                button {
                    class: "primary ghost",
                    onclick: move |e: MouseEvent| {
                        let p = e.client_coordinates();
                        let rows = places
                            .iter()
                            .map(|(words, place)| {
                                let place = place.clone();
                                MenuItem::call(words, Callback::new(move |()| nav.go(place.clone())))
                            })
                            .collect();
                        shell.menu(p.x, p.y, rows);
                    },
                    "Browse folders"
                }
            }
        }
    }
}

/// Where a press on a part goes: its folder in the Drive tree (a file's is
/// the one it is in), or on a computer. `None`: the tree has no such folder.
fn part_place(part: &Part, files: &LoroDoc) -> Option<Place> {
    if !part.in_tree() {
        return Some(Place::Location {
            loc: part.location.clone(),
            path: part.path.clone(),
        });
    }
    let folder = match tree::resolve(files, &part.path)? {
        Some(e) if e.dir => Some(e.id),
        Some(e) => tree::parent_of(files, e.id),
        None => None,
    };
    Some(Place::Drive(folder.map(tree::id_string)))
}

/// Open a part; `false` when its folder is not there. One lent by another
/// org is looked at in that org, the way a project it shares is; its Drive
/// tree is not known here, so that opens at the top.
fn open_part(nav: Nav, from: &Sources, part: &Part) -> bool {
    let org = part.space_in(&from.space);
    let lent = org != from.space;
    let place = if lent && part.in_tree() {
        Some(Place::Drive(None))
    } else {
        part_place(part, &from.files.peek())
    };
    match place {
        Some(place) if lent => nav.go_in(org, place),
        Some(place) => nav.go(place),
        None => return false,
    }
    true
}

/// A folder of the project: what it is called and where it is.
#[component]
fn PartRow(
    from: Sources,
    project: String,
    /// The project's name.
    called: String,
    part: Part,
    spot: Spot,
    mine: bool,
) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let name = part_name(&part);
    let gone = spot.holder == Holder::Gone;
    // A computer of this org: on or off, and it can keep a copy on the node.
    let on = match spot.holder {
        Holder::Computer(_) => spot.up,
        _ => None,
    };
    let open = {
        let (from, part, name) = (from.clone(), part.clone(), name.clone());
        move |_: MouseEvent| {
            if !open_part(nav, &from, &part) {
                shell.toast(format!("{name} is not in Drive now"));
            }
        }
    };
    let keep = use_callback({
        let (reg, project, id) = (from.reg.clone(), project.clone(), part.id.clone());
        move |on: bool| {
            reg.edit(|d| {
                let _ = proj::set_part_available(d, &project, &id, on);
            });
        }
    });
    let take = use_callback({
        let (reg, id, name) = (from.reg.clone(), part.id.clone(), name.clone());
        move |()| {
            let Some(taken) = reg.edit(|d| proj::take_part(d, &project, &id)) else {
                shell.toast(format!("{name} could not be taken out"));
                return;
            };
            let reg = reg.clone();
            undoable(shell, format!("Took {name} out of {called}"), move |()| {
                put_back(&reg, &taken);
            });
        }
    });
    // On a phone what is rarely done to a folder is behind its "…".
    let phone = shell.form() == FormFactor::Phone;
    let more = {
        let (name, kept) = (name.clone(), part.available);
        move |e: MouseEvent| {
            let mut rows = Vec::new();
            if on.is_some() {
                let always = Callback::new(move |()| keep.call(!kept));
                rows.push(MenuItem::call("Always available", always).checked(kept));
            }
            let out = MenuItem::call("Take out of project", take).icon(icons::X);
            rows.push(out.danger());
            let p = e.client_coordinates();
            crate::folder::open_menu_of(shell, &name, (p.x, p.y), rows);
        }
    };
    rsx! {
        div { class: "part",
            button { class: "partmain", disabled: gone, onclick: open,
                img { src: icon("Folder"), alt: "", draggable: false }
                crate::working::PartState {
                    files: from.files.clone(),
                    reg: from.reg.clone(),
                    label: name.clone(),
                    part: (part.space_in(&from.space) == from.space).then(|| part.clone()),
                    at: spot.words(),
                    live: on,
                }
            }
            if mine && phone {
                button { class: "lmore", "aria-label": "More for {name}", "aria-haspopup": "menu", onclick: more,
                    IconView { icon: icons::MORE, size: 20.0 }
                }
            } else if mine {
                if on.is_some() {
                    label { class: "pin", title: "Keep a copy that is there while the computer is off",
                        input {
                            r#type: "checkbox",
                            checked: part.available,
                            onchange: move |e: FormEvent| keep.call(e.checked()),
                        }
                        span { "Always available" }
                    }
                }
                button {
                    class: "x",
                    title: "Take {name} out of the project",
                    "aria-label": "Take {name} out of the project",
                    onclick: move |_| take.call(()),
                    "✕"
                }
            }
        }
    }
}

/// The files that changed last: a press picks one, a second one looks into
/// it, and the arrow keys walk them.
#[component]
fn NewestFiles(items: Vec<Item>, space: String) -> Element {
    let mut nav = use_nav();
    let shell = use_shell();
    let picked = (nav.selected)().map(|i| i.key());
    let all = Rc::new(items);
    rsx! {
        div { class: "list wheres newest", role: "listbox", "aria-label": "Newest files",
            for i in all.iter() {
                {
                    let on = picked.as_deref() == Some(i.key().as_str());
                    let away = !i.online && i.available.is_none();
                    let (press, look, list) = (i.clone(), i.clone(), all.clone());
                    rsx! {
                        div {
                            key: "{i.key()}",
                            class: format!("row{}{}", if on { " on" } else { "" }, if away { " away" } else { "" }),
                            role: "option",
                            "aria-selected": on,
                            onclick: move |_| {
                                nav.visible.set(list.clone());
                                crate::look::press(nav, shell, press.clone());
                            },
                            ondoubleclick: move |_| crate::look::open(nav, look.clone()),
                            KindIcon { icon: icon(&i.kind.icon), thumb: crate::items::row_thumb(i, &space) }
                            span { class: "lname",
                                span { class: "nm", title: "{i.name}", "{i.name}" }
                                span { class: "cat", title: "{i.at}", "{ago(i.mtime)} · {crate::results::place_line(i)}" }
                            }
                            span { class: "lsize", "{human(i.size)}" }
                        }
                    }
                }
            }
        }
    }
}

/// A folder as a project takes it: where it is, and its name there.
#[derive(Clone, Debug, PartialEq)]
pub struct AsPart {
    /// A location's id, or [`proj::TREE`] for the Drive.
    pub location: String,
    pub path: String,
    pub label: String,
}

impl AsPart {
    pub fn new(location: &str, path: &str, label: &str) -> AsPart {
        AsPart {
            location: location.to_string(),
            path: path.trim_matches('/').to_string(),
            label: label.to_string(),
        }
    }

    /// The part of `p` that is this folder.
    pub fn part_of<'a>(&self, p: &'a proj::Project) -> Option<&'a proj::Part> {
        p.parts.iter().find(|x| {
            // Another org's Drive has folders of the same path.
            x.location == self.location
                && x.path == self.path
                && (!x.in_tree() || x.space.is_empty())
        })
    }
}

/// Make a folder part of a project, or no longer, with an Undo.
fn toggle_part(shell: Shell, reg: &Doc, project: &proj::Project, folder: &AsPart) {
    let (reg, pid) = (reg.clone(), project.id.clone());
    match folder.part_of(project).cloned() {
        Some(part) => {
            // Back under the same id: its share links name it by that.
            let Some(taken) = reg.edit(|d| proj::take_part(d, &pid, &part.id)) else {
                shell.toast(format!("It could not be taken out of {}", project.name));
                return;
            };
            undoable(shell, format!("Taken out of {}", project.name), move |()| {
                reg.edit(|d| {
                    let _ = proj::put_back(d, &taken);
                });
            });
        }
        None => {
            let AsPart {
                location,
                path,
                label,
            } = folder;
            let Ok(id) = reg.edit(|d| proj::add_part(d, &pid, label, location, path)) else {
                return;
            };
            undoable(shell, format!("Added to {}", project.name), move |()| {
                reg.edit(|d| {
                    let _ = proj::remove_part(d, &pid, &id);
                });
            });
        }
    }
}

/// More projects than this are picked in a sheet, not in the menu itself.
const IN_MENU: usize = 6;

/// A menu's rows for the projects a folder can be part of, ticked where it
/// is (none: there are no projects).
pub fn part_rows(shell: Shell, space: &str, reg: &Doc, folder: &AsPart) -> Vec<MenuItem> {
    let projects = proj::projects(&reg.peek());
    if projects.len() > IN_MENU {
        let (space, folder) = (space.to_string(), folder.clone());
        let pick = move |()| open_part_sheet(shell, space.clone(), folder.clone());
        let pick = as_window(move || Callback::new(pick));
        return vec![MenuItem::call("Projects…", pick).icon(icons::LAYERS)];
    }
    let mut rows = Vec::new();
    if !projects.is_empty() {
        rows.push(MenuItem::heading("Projects"));
    }
    for p in projects {
        let on = folder.part_of(&p).is_some();
        let (reg, folder, name) = (reg.clone(), folder.clone(), p.name.clone());
        let toggle = move |()| toggle_part(shell, &reg, &p, &folder);
        let toggle = as_window(move || Callback::new(toggle));
        rows.push(MenuItem::call(name, toggle).checked(on));
    }
    rows
}

/// The projects a folder can be part of, as a sheet.
fn open_part_sheet(shell: Shell, space: String, folder: AsPart) {
    as_window(|| {
        shell.open_sheet(
            SheetSpec::new(move |()| {
                rsx! {
                    PartOf { space: space.clone(), folder: folder.clone() }
                }
            })
            .title("Projects"),
        );
    });
}

#[component]
fn PartOf(space: String, folder: AsPart) -> Element {
    let shell = use_shell();
    let reg = use_doc(space_doc(&space));
    rsx! {
        div { class: "sheetlist",
            for p in proj::projects(&reg.loro()) {
                {
                    let on = folder.part_of(&p).is_some();
                    let (reg, folder, it) = (reg.clone(), folder.clone(), p.clone());
                    rsx! {
                        button {
                            key: "{p.id}",
                            class: "sheetrow",
                            "aria-pressed": on,
                            onclick: move |_| toggle_part(shell, &reg, &it, &folder),
                            img { class: "sicon", src: icon(project_icon(&p.kind)), alt: "" }
                            span { class: "leftname", "{p.name}" }
                            if on {
                                IconView { icon: icons::CHECK, size: 18.0 }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Which projects an app document is in, in the inspector.
#[component]
pub fn DocProjects(reg: Doc, doc_id: String) -> Element {
    let r = reg.loro();
    let projects = proj::projects(&r);
    if projects.is_empty() {
        return rsx! {};
    }
    rsx! {
        section { class: "isec",
            h4 { "Projects" }
            for p in projects {
                {
                    let on = p.docs.contains(&doc_id);
                    let (reg, pid, did) = (reg.clone(), p.id.clone(), doc_id.clone());
                    rsx! {
                        label { key: "{p.id}", class: "pin",
                            input {
                                r#type: "checkbox",
                                checked: on,
                                onchange: move |e: FormEvent| {
                                    let v = e.checked();
                                    reg.edit(|d| {
                                        let _ = proj::link_doc(d, &pid, &did, v);
                                    });
                                },
                            }
                            img { class: "sicon", src: icon(project_icon(&p.kind)), alt: "" }
                            span { "{p.name}" }
                        }
                    }
                }
            }
        }
    }
}

// ── who else sees it ────────────────────────────────────────────────────

/// Which other orgs see this project. It stays this org's; their members
/// see its folders and documents. Nothing, not even a heading,
/// when there is no other org.
#[component]
fn SharedWith(
    reg: Doc,
    project: String,
    /// The other orgs this person is in.
    orgs: Vec<String>,
    /// Those it is shared with.
    with: Vec<String>,
) -> Element {
    let mut others = orgs;
    for org in &with {
        if !others.contains(org) {
            others.push(org.clone());
        }
    }
    if others.is_empty() {
        return rsx! {};
    }
    rsx! {
        h2 { class: "sec", "Shared with" }
        div { class: "orgpicks",
            for org in others {
                {
                    let on = with.contains(&org);
                    let (reg, project, to) = (reg.clone(), project.clone(), org.clone());
                    rsx! {
                        label { key: "{org}", class: "pin",
                            input {
                                r#type: "checkbox",
                                checked: on,
                                onchange: move |e: FormEvent| {
                                    let on = e.checked();
                                    reg.edit(|d| {
                                        let _ = proj::share_with_org(d, &project, &to, on);
                                    });
                                },
                            }
                            span { "{org}" }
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

    fn part(location: &str, path: &str) -> Part {
        Part {
            location: location.into(),
            path: path.into(),
            ..Part::default()
        }
    }

    #[test]
    fn a_part_opens_at_its_folder() {
        let files = LoroDoc::new();
        let songs = tree::mkdir(&files, None, "Songs").unwrap();
        let boats = tree::mkdir(&files, Some(songs), "Paper Boats").unwrap();
        tree::create_file(&files, Some(boats), "chart.pdf").unwrap();
        files.commit();
        let at = |id| Some(Place::Drive(Some(tree::id_string(id))));

        assert_eq!(
            part_place(&part(proj::TREE, "Songs/Paper Boats"), &files),
            at(boats)
        );
        // A file's is the folder it is in; the whole tree, its top.
        assert_eq!(
            part_place(&part(proj::TREE, "Songs/Paper Boats/chart.pdf"), &files),
            at(boats)
        );
        assert_eq!(
            part_place(&part(proj::TREE, ""), &files),
            Some(Place::Drive(None))
        );
        assert_eq!(part_place(&part(proj::TREE, "Songs/Gone"), &files), None);
        assert_eq!(
            part_place(&part("studio-music", "Paper Boats"), &files),
            Some(Place::Location {
                loc: "studio-music".into(),
                path: "Paper Boats".into(),
            })
        );
    }
}
