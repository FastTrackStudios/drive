//! What is done with many picked things at once ([`crate::select`]): the
//! bar over the list ([`PickBar`]), the same as a menu ([`Acts`]), and the
//! details of many ([`Together`]) with the tags they share. Each act is one
//! edit of the document, however many things it is for, and has an Undo.

use std::collections::HashMap;
use std::rc::Rc;

use app_shell::gestures::Detent;
use app_shell::ui::{FormFactor, Icon, IconView, SheetSpec, Shell, icons, use_shell};
use dioxus::core::Runtime;
use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc};
use drive_files::projects::{self, Project};
use drive_files::{adopt, files_doc, space_doc, tree};
use drive_spine::tags::{self, Library, NewTag, TagError, Target};
use loro::{LoroDoc, TreeID};

use crate::browser::{Item, KindIcon, Src, icon, project_icon, sidecar_url};
use crate::common::{counted, human, number, undoable};
use crate::move_to;
use crate::nav::{Nav, use_nav};
use crate::select;
use crate::tags::target_of;

const TRASH: Icon = Icon(&[
    "M10 11v6",
    "M14 11v6",
    "M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6",
    "M3 6h18",
    "M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2",
]);

/// More things than this are not made parts of a project one by one.
const PIECES_MAX: usize = 200;

/// Runs `f` as the window, not the component it is called from: an Undo or
/// a sheet it makes still works once that component is gone.
pub fn lasting<R>(f: impl FnOnce() -> R) -> R {
    Runtime::current().in_scope(ScopeId::APP, f)
}

fn undo_later(shell: Shell, words: String, undo: impl FnMut(()) + 'static) {
    lasting(|| undoable(shell, words, undo));
}

// ── what they are ───────────────────────────────────────────────────────

/// The tab's picked items, in the list's order (subscribes).
fn picked(nav: Nav) -> Vec<Item> {
    select::marks(nav).items(&select::listed(nav))
}

/// The size of them all: `None` with a folder among them (its size is not
/// known here), or with nothing that has one.
fn size_of(items: &[Item]) -> Option<u64> {
    let sum: u64 = items.iter().map(|i| i.size).sum();
    (sum > 0 && !items.iter().any(|i| i.dir)).then_some(sum)
}

/// What they are, in words: `12 files, 3 folders`.
fn sum_up(items: &[Item]) -> String {
    let folders = items.iter().filter(|i| i.dir).count();
    let is_doc = |i: &&Item| !i.dir && matches!(i.src, Src::Doc { .. });
    let docs = items.iter().filter(is_doc).count();
    [
        (items.len() - folders - docs, "file"),
        (folders, "folder"),
        (docs, "document"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, one)| counted(n, one))
    .collect::<Vec<_>>()
    .join(", ")
}

/// What they are tagged as, each once (two copies of a file are one).
fn targets_of(items: &[Item]) -> Vec<Target> {
    let mut seen = std::collections::HashSet::new();
    items
        .iter()
        .filter_map(target_of)
        .filter(|t| seen.insert(t.clone()))
        .collect()
}

// ── the bar ─────────────────────────────────────────────────────────────

/// The bar over the list while more than one is picked, or the ticks are
/// out: how many, how big, what can be done with them.
#[component]
pub fn PickBar(space: String) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let hands = crate::item_menu::use_hands(&space);
    if !select::picking(nav) {
        return rsx! {};
    }
    let marks = select::marks(nav);
    let list = select::listed(nav);
    let items = marks.items(&list);
    let n = items.len();
    let size = size_of(&items).map(human);
    let more_to_pick = marks.choosing() && n < list.len();
    let one = items.first().filter(|_| n == 1).cloned();
    rsx! {
        div { class: "pickbar", role: "toolbar", "aria-label": "Selected",
            button {
                class: "pickact",
                title: "Clear",
                "aria-label": "Clear",
                onclick: move |_| select::clear(nav),
                IconView { icon: icons::X, size: 18.0 }
            }
            span { class: "pickcount", role: "status",
                b { "{number(n)} selected" }
                if let Some(size) = size {
                    i { "{size}" }
                }
            }
            if more_to_pick {
                button { class: "pickact worded", onclick: move |_| select::pick_all(nav), "All" }
            }
            Acts { space }
            if let Some(item) = one {
                button {
                    class: "pickact",
                    title: "More",
                    "aria-label": "More",
                    onclick: move |e: MouseEvent| {
                        let p = e.client_coordinates();
                        let rows = hands.item_rows(&item);
                        // A menu opens downwards, and the bar is at the foot.
                        let above = p.y - 34.0 * rows.len() as f64 - 36.0;
                        shell.menu(p.x - 90.0, above, rows);
                    },
                    IconView { icon: icons::MORE, size: 18.0 }
                }
            }
        }
    }
}

/// What can be done with the picked things, as buttons: only what works
/// for every one of them.
#[component]
pub fn Acts(space: String) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let items = picked(nav);
    let f = files.loro();
    let targets = Rc::new(targets_of(&items));
    // The Trash itself stays where it is, and what is in it.
    let ids = tree_ids(&items)
        .map(|ids| tree::trashable(&f, &ids))
        .filter(|ids| !ids.is_empty());
    // Another org's project is looked at, not put into one's own.
    let pieces = pieces_of(&items, &f)
        .filter(|_| (nav.within)().is_none())
        .filter(|_| !projects::projects(&reg.loro()).is_empty())
        .map(Rc::new);
    let (tag_space, move_space) = (space.clone(), space.clone());
    // Where they go is chosen among this org's own folders.
    let going = ids.clone().filter(|ids| {
        (nav.within)().is_none() && move_to::movable(&f, &adopt::adoptions(&reg.loro()), ids)
    });
    rsx! {
        if !targets.is_empty() {
            Act {
                icon: icons::TAG,
                word: "Tag",
                on_press: move |()| tags_sheet(shell, tag_space.clone(), targets.clone()),
            }
        }
        if let Some(pieces) = pieces {
            Act {
                icon: icons::LAYERS,
                word: "Add to project",
                on_press: move |()| projects_sheet(shell, space.clone(), pieces.clone()),
            }
        }
        if let Some(ids) = going {
            Act {
                icon: move_to::MOVE,
                word: "Move to…",
                on_press: move |()| move_to::ask(shell, nav, move_space.clone(), ids.clone()),
            }
        }
        if let Some(ids) = ids {
            Act {
                icon: TRASH,
                word: "Move to Trash",
                on_press: move |()| to_trash(shell, nav, &files, &ids),
            }
        }
    }
}

#[component]
fn Act(icon: Icon, word: &'static str, on_press: EventHandler<()>) -> Element {
    let shell = use_shell();
    rsx! {
        button {
            class: "pickact",
            title: "{word}",
            "aria-label": "{word}",
            onclick: move |_| {
                on_press.call(());
                shell.close_popup();
            },
            IconView { icon, size: 18.0 }
            span { "{word}" }
        }
    }
}

// ── the Trash ───────────────────────────────────────────────────────────

/// Their entries in the Drive tree, when they are all of it.
pub fn tree_ids(items: &[Item]) -> Option<Vec<TreeID>> {
    let ids: Option<Vec<TreeID>> = items
        .iter()
        .map(|i| match &i.src {
            Src::Tree { id, .. } => tree::parse_id(id),
            _ => None,
        })
        .collect();
    ids.filter(|ids| !ids.is_empty())
}

fn to_trash(shell: Shell, nav: Nav, files: &Doc, ids: &[TreeID]) {
    let Ok(gone) = files.edit(|d| tree::trash_all(d, ids)) else {
        shell.toast("They could not be moved.");
        return;
    };
    if gone.is_empty() {
        return;
    }
    select::clear(nav);
    let words = format!("{} moved to Trash", counted(gone.len(), "item"));
    let files = files.clone();
    undo_later(shell, words, move |()| {
        if files.edit(|d| tree::untrash(d, &gone)).is_err() {
            shell.toast("Some could not be put back.");
        }
    });
}

// ── projects ────────────────────────────────────────────────────────────

/// What a project takes in: a folder, or an app's document.
#[derive(Clone, Debug, PartialEq)]
enum Piece {
    Folder {
        label: String,
        location: String,
        path: String,
    },
    Doc(String),
}

/// What was put into a project, to take out again.
enum Put {
    Part(String),
    Doc(String),
}

impl Piece {
    fn is_in(&self, p: &Project) -> bool {
        match self {
            Piece::Folder { location, path, .. } => p.parts.iter().any(|x| {
                x.space.is_empty() && x.location == *location && x.path == path.trim_matches('/')
            }),
            Piece::Doc(id) => p.docs.contains(id),
        }
    }

    fn put(&self, doc: &LoroDoc, project: &str) -> Option<Put> {
        match self {
            Piece::Folder {
                label,
                location,
                path,
            } => projects::add_part(doc, project, label, location, path)
                .ok()
                .map(Put::Part),
            Piece::Doc(id) => projects::link_doc(doc, project, id, true)
                .ok()
                .map(|()| Put::Doc(id.clone())),
        }
    }
}

/// The items as a project takes them, when it takes every one of them.
fn pieces_of(items: &[Item], files: &LoroDoc) -> Option<Vec<Piece>> {
    if items.is_empty() || items.len() > PIECES_MAX {
        return None;
    }
    let folder = |i: &Item, location: &str, path: String| Piece::Folder {
        label: i.name.clone(),
        location: location.to_string(),
        path,
    };
    items
        .iter()
        .map(|i| match &i.src {
            Src::Doc { id, .. } => Some(Piece::Doc(id.clone())),
            Src::Index { location, path, .. } if i.dir => Some(folder(i, location, path.clone())),
            Src::Tree { id, .. } if i.dir => {
                tree::parse_id(id).map(|id| folder(i, projects::TREE, tree::path_of(files, id)))
            }
            _ => None,
        })
        .collect()
}

fn projects_sheet(shell: Shell, space: String, pieces: Rc<Vec<Piece>>) {
    lasting(|| {
        shell.open_sheet(
            SheetSpec::new(move |()| {
                rsx! {
                    IntoProject { space: space.clone(), pieces: pieces.clone() }
                }
            })
            .title("Add to project"),
        );
    });
}

/// The projects they can go into; ticked: the ones that have them all.
#[component]
fn IntoProject(space: String, pieces: Rc<Vec<Piece>>) -> Element {
    let shell = use_shell();
    let reg = use_doc(space_doc(&space));
    let projects = projects::projects(&reg.loro());
    rsx! {
        div { class: "sheetlist",
            for p in projects {
                {
                    let there = pieces.iter().all(|x| x.is_in(&p));
                    let (id, kind, name) = (p.id.clone(), p.kind.clone(), p.name.clone());
                    let (reg, pieces) = (reg.clone(), pieces.clone());
                    rsx! {
                        button {
                            key: "{id}",
                            class: "sheetrow",
                            disabled: there,
                            onclick: move |_| {
                                shell.close_top_sheet();
                                add_to(shell, &reg, &p, &pieces);
                            },
                            img { class: "sicon", src: icon(project_icon(&kind)), alt: "" }
                            span { class: "rowname", "{name}" }
                            if there {
                                IconView { icon: icons::CHECK, size: 18.0 }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn add_to(shell: Shell, reg: &Doc, project: &Project, pieces: &[Piece]) {
    let put: Vec<Put> = reg.edit(|d| {
        pieces
            .iter()
            .filter(|x| !x.is_in(project))
            .filter_map(|x| x.put(d, &project.id))
            .collect()
    });
    if put.is_empty() {
        return;
    }
    let words = format!("{} added to {}", counted(put.len(), "item"), project.name);
    let (reg, id) = (reg.clone(), project.id.clone());
    undo_later(shell, words, move |()| {
        reg.edit(|d| {
            for x in &put {
                let _ = match x {
                    Put::Part(part) => projects::remove_part(d, &id, part),
                    Put::Doc(doc) => projects::link_doc(d, &id, doc, false),
                };
            }
        });
    });
}

// ── their tags ──────────────────────────────────────────────────────────

/// How many of `targets` have each tag, the ones most of them have first.
fn spread(lib: &Library, targets: &[Target]) -> Vec<(String, usize)> {
    let mut have: HashMap<String, usize> = HashMap::new();
    for id in targets.iter().flat_map(|t| lib.on(t).tag_ids()) {
        *have.entry(id).or_default() += 1;
    }
    in_order(lib, have)
}

/// The most counted first, then by name.
fn in_order(lib: &Library, counts: HashMap<String, usize>) -> Vec<(String, usize)> {
    let mut named: Vec<(usize, String, String)> = counts
        .into_iter()
        .map(|(id, n)| (n, lib.label(&id).to_lowercase(), id))
        .collect();
    named.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| (&a.1, &a.2).cmp(&(&b.1, &b.2))));
    named.into_iter().map(|(n, _, id)| (id, n)).collect()
}

/// Put a tag on all of them; `tag`: `None` makes one called `name`.
fn give(shell: Shell, doc: &Doc, targets: &[Target], tag: Option<String>, name: &str, by: &str) {
    let (new, now) = (tag.is_none(), crate::host::now_ms() as i64);
    let given = doc.edit(|d| {
        let id = match tag {
            Some(id) => id,
            None => {
                let new = NewTag {
                    name,
                    ..NewTag::default()
                };
                tags::create(d, new, by, now)?
            }
        };
        let got = tags::tag_all(d, targets, &id, by, now)?;
        Ok::<_, TagError>((id, got))
    });
    let Ok((id, got)) = given else {
        shell.toast("They could not be tagged.");
        return;
    };
    if got.is_empty() {
        return;
    }
    let words = format!("{} tagged {name}", counted(got.len(), "item"));
    let doc = doc.clone();
    undo_later(shell, words, move |()| {
        doc.edit(|d| {
            let _ = tags::untag_all(d, &got, &id);
            // Made for them: it goes too, unless it is in use by now.
            if new && Library::load(d).tagged(&id).is_empty() {
                let _ = tags::delete(d, &id);
            }
        });
    });
}

/// Take a tag off all of them.
fn take(shell: Shell, doc: &Doc, targets: &[Target], tag: &str, name: &str) {
    let Ok(was) = doc.edit(|d| tags::untag_all(d, targets, tag)) else {
        shell.toast("The tag could not be removed.");
        return;
    };
    if was.is_empty() {
        return;
    }
    let words = format!("{name} removed from {}", counted(was.len(), "item"));
    let doc = doc.clone();
    undo_later(shell, words, move |()| {
        let _ = doc.edit(|d| tags::retag_all(d, &was));
    });
}

fn tags_sheet(shell: Shell, space: String, targets: Rc<Vec<Target>>) {
    lasting(|| {
        let title = format!("Tag {}", counted(targets.len(), "item"));
        shell.open_sheet(
            SheetSpec::new(move |()| {
                rsx! {
                    div { class: "tagsheet",
                        TagsTogether { space: space.clone(), targets: targets.clone(), open: true }
                    }
                }
            })
            .title(title)
            .detents(Detent::Medium, &[Detent::Medium, Detent::Large]),
        );
    });
}

/// How many tags are offered at a time.
const OFFERED: usize = 8;

/// The tags of many things: the ones they all have, the ones some have (a
/// press gives them to the rest), and a field for another. `open`: the
/// field is there from the start (a sheet that is only this).
#[component]
pub fn TagsTogether(
    space: String,
    targets: ReadSignal<Rc<Vec<Target>>>,
    #[props(default)] open: bool,
) -> Element {
    let shell = use_shell();
    let doc = use_doc(tags::tags_doc(&space));
    let by = crate::tags::me();
    let library = {
        let doc = doc.clone();
        use_memo(move || Rc::new(Library::load(&doc.loro())))
    };
    let have = use_memo(move || spread(&library.read(), &targets.read()));
    let used = use_memo(move || {
        let lib = library.read();
        in_order(&lib, lib.counts())
    });
    let mut adding = use_signal(|| open);
    let mut text = use_signal(String::new);
    let mut at = use_signal(|| 0usize);
    let (lib, have, q) = (library(), have(), text());
    let all = targets.read().len();
    let phone = shell.form() == FormFactor::Phone;
    let typed = !q.trim().is_empty();
    // What to offer: matches for what is typed, else the most used ones.
    let whole = |id: &str| have.iter().any(|(h, n)| h == id && *n == all);
    let mut offers: Vec<(Option<String>, String, &'static str)> = if !adding() {
        Vec::new()
    } else if typed {
        lib.suggest(&q)
            .into_iter()
            .filter(|t| !whole(&t.id))
            .take(OFFERED)
            .map(|t| (Some(t.id.clone()), lib.label(&t.id), t.color.hex()))
            .collect()
    } else {
        used.read()
            .iter()
            .filter(|(id, _)| !whole(id))
            .filter_map(|(id, _)| lib.get(id))
            .take(OFFERED)
            .map(|t| (Some(t.id.clone()), lib.label(&t.id), t.color.hex()))
            .collect()
    };
    if adding() && typed && lib.resolve(&q).is_empty() {
        offers.push((None, q.trim().to_string(), "#52525b"));
    }
    let n = offers.len();
    let sel = at().min(n.saturating_sub(1));
    let chosen = offers
        .get(sel)
        .map(|(id, name, _)| (id.clone(), name.clone()));
    let add = {
        let (doc, by) = (doc.clone(), by.clone());
        move |id: Option<String>, name: String| {
            give(shell, &doc, &targets.peek(), id, &name, &by);
            text.set(String::new());
            at.set(0);
        }
    };
    let mut add_chosen = add.clone();
    rsx! {
        div { class: "tagbox",
            if !have.is_empty() {
                div { class: "tagchips",
                    for (id , n) in have {
                        if let Some(t) = lib.get(&id) {
                            {
                                let label = lib.label(&id);
                                let (give_doc, take_doc) = (doc.clone(), doc.clone());
                                let (give_id, take_id) = (id.clone(), id.clone());
                                let (give_name, take_name) = (label.clone(), label.clone());
                                let by = by.clone();
                                rsx! {
                                    span {
                                        key: "{id}",
                                        class: if n == all { "tagchip" } else { "tagchip some" },
                                        style: "--tag: {t.color.hex()}",
                                        if n == all {
                                            span { class: "tagname", "{label}" }
                                        } else {
                                            button {
                                                class: "tagname",
                                                title: "Tag all {number(all)} {label}",
                                                onclick: move |_| give(
                                                    shell,
                                                    &give_doc,
                                                    &targets.peek(),
                                                    Some(give_id.clone()),
                                                    &give_name,
                                                    &by,
                                                ),
                                                "{label}"
                                                i { "{number(n)} of {number(all)}" }
                                            }
                                        }
                                        button {
                                            class: "tagx",
                                            title: "Remove {label} from all",
                                            "aria-label": "Remove {label} from all",
                                            onclick: move |_| take(shell, &take_doc, &targets.peek(), &take_id, &take_name),
                                            "×"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if adding() {
                div { class: "tagadder",
                    input {
                        class: "taginput",
                        placeholder: "Tag name",
                        "aria-label": "Tag name",
                        value: "{q}",
                        // A phone's keyboard would hide the tags to press.
                        onmounted: move |e: MountedEvent| async move {
                            if !phone {
                                let _ = e.data().set_focus(true).await;
                            }
                        },
                        oninput: move |e| {
                            text.set(e.value());
                            at.set(0);
                        },
                        // A press on a tag keeps the focus here, so this is
                        // one anywhere else.
                        onblur: move |_| {
                            if !open {
                                adding.set(false);
                            }
                        },
                        onkeydown: move |e: KeyboardEvent| {
                            match e.key().to_string().as_str() {
                                "Enter" => {
                                    e.prevent_default();
                                    if !typed {
                                        adding.set(open);
                                    } else if let Some((id, name)) = chosen.clone() {
                                        add_chosen(id, name);
                                    }
                                }
                                "Escape" if !open => adding.set(false),
                                "ArrowDown" if n > 0 => {
                                    e.prevent_default();
                                    at.set((sel + 1) % n);
                                }
                                "ArrowUp" if n > 0 => {
                                    e.prevent_default();
                                    at.set((sel + n - 1) % n);
                                }
                                _ => {}
                            }
                        },
                    }
                    if n > 0 {
                        div { class: "tagsuggest",
                            for (i , (id , name , color)) in offers.into_iter().enumerate() {
                                {
                                    let mut add = add.clone();
                                    let (new, label) = (id.is_none(), name.clone());
                                    rsx! {
                                        button {
                                            key: "{i}",
                                            class: if typed && i == sel { "tagopt on" } else { "tagopt" },
                                            onmousedown: move |e: MouseEvent| e.prevent_default(),
                                            onclick: move |_| add(id.clone(), name.clone()),
                                            span { class: "tagdot", style: "--tag: {color}" }
                                            if new {
                                                "Create “{label}”"
                                            } else {
                                                "{label}"
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                button { class: "tagadd", onclick: move |_| adding.set(true), "+ Tag" }
            }
        }
    }
}

// ── the details of many ─────────────────────────────────────────────────

/// The details column while many are picked: what they are, and the tags
/// they have together.
#[component]
pub fn Together(space: String) -> Element {
    let nav = use_nav();
    let items = picked(nav);
    let size = size_of(&items).map(human);
    let targets = Rc::new(targets_of(&items));
    let left_out = items.iter().filter(|i| target_of(i).is_none()).count();
    rsx! {
        aside { class: "inspector many",
            div { class: "ihead",
                button {
                    class: "x",
                    title: "Clear",
                    "aria-label": "Clear",
                    onclick: move |_| select::clear(nav),
                    "✕"
                }
            }
            div { class: "pile",
                for i in items.iter().take(3) {
                    KindIcon {
                        key: "{i.key()}",
                        icon: icon(&i.kind.icon),
                        thumb: sidecar_url(i, &space, drive_sidecars::Kind::Thumb256),
                    }
                }
            }
            h2 { class: "iname", "{number(items.len())} selected" }
            span { class: "ikind",
                "{sum_up(&items)}"
                if let Some(size) = size {
                    " · {size}"
                }
            }
            if !targets.is_empty() {
                section { class: "isec",
                    h4 { "Tags" }
                    TagsTogether { space: space.clone(), targets }
                    if left_out > 0 {
                        p { class: "hint", "{counted(left_out, \"item\")} can't be tagged" }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_spine::kinds::Kinds;

    fn item(name: &str, dir: bool, size: u64, src: Src) -> Item {
        Item {
            name: name.into(),
            dir,
            size,
            mtime: 0,
            kind: Kinds::load(&LoroDoc::new()).of_file(name, dir).clone(),
            src,
            at: String::new(),
            online: true,
            copies: 1,
            kept: None,
            available: None,
        }
    }

    fn on_disk(path: &str, dir: bool, sampled: &str) -> Item {
        let src = Src::Index {
            location: "loc1".into(),
            path: path.into(),
            sampled: sampled.into(),
        };
        item(path, dir, 1000, src)
    }

    fn document(id: &str) -> Item {
        let src = Src::Doc {
            id: id.into(),
            peers: 0,
        };
        item(id, false, 0, src)
    }

    #[test]
    fn many_are_summed_up_in_words() {
        let files = [on_disk("a.wav", false, "1"), on_disk("b.wav", false, "2")];
        assert_eq!(sum_up(&files), "2 files");
        assert_eq!(size_of(&files), Some(2000));
        let mixed = [
            on_disk("a.wav", false, "1"),
            on_disk("Drums", true, ""),
            document("studio:song:paper-boats"),
        ];
        assert_eq!(sum_up(&mixed), "1 file, 1 folder, 1 document");
        assert_eq!(size_of(&mixed), None, "a folder's size is not known");
        assert_eq!(size_of(&[document("a")]), None);
    }

    #[test]
    fn copies_of_a_file_are_tagged_once() {
        let items = [
            on_disk("a.wav", false, "same"),
            on_disk("copy of a.wav", false, "same"),
            on_disk("Drums", true, ""),
        ];
        assert_eq!(targets_of(&items), [Target::Content("same".into())]);
    }

    #[test]
    fn the_tags_most_of_them_have_come_first() {
        let d = LoroDoc::new();
        let make = |name| {
            let new = NewTag {
                name,
                ..NewTag::default()
            };
            tags::create(&d, new, "mia", 1).unwrap()
        };
        let (drums, loud, kick) = (make("Drums"), make("Loud"), make("Kick"));
        let things: Vec<Target> = (0..3).map(|n| Target::Content(n.to_string())).collect();
        tags::tag_all(&d, &things, &drums, "mia", 1).unwrap();
        tags::tag_all(&d, &things[..1], &loud, "mia", 1).unwrap();
        tags::tag_all(&d, &things[1..2], &kick, "mia", 1).unwrap();
        let elsewhere = [Target::Content("9".into())];
        tags::tag_all(&d, &elsewhere, &loud, "mia", 1).unwrap();
        d.commit();
        let lib = Library::load(&d);
        let have = spread(&lib, &things);
        assert_eq!(have, [(drums, 3), (kick, 1), (loud, 1)]);
        assert!(spread(&lib, &[Target::Content("none".into())]).is_empty());
    }

    #[test]
    fn a_project_takes_folders_and_documents_all_or_none() {
        let files = LoroDoc::new();
        let songs = tree::mkdir(&files, None, "Songs").unwrap();
        let kept = Src::Tree {
            id: tree::id_string(songs),
            hash: String::new(),
        };
        let kept = item("Songs", true, 0, kept);
        let some = [kept.clone(), on_disk("Drums/", true, ""), document("d1")];
        let pieces = pieces_of(&some, &files).unwrap();
        assert_eq!(pieces.len(), 3);
        assert!(pieces_of(&[kept, on_disk("a.wav", false, "1")], &files).is_none());
        assert!(pieces_of(&[], &files).is_none());

        let reg = LoroDoc::new();
        let id = projects::add_project(&reg, "Paper Boats", "Project").unwrap();
        for p in &pieces {
            assert!(p.put(&reg, &id).is_some());
        }
        reg.commit();
        let project = projects::projects(&reg).remove(0);
        assert!(pieces.iter().all(|p| p.is_in(&project)), "not put in twice");
    }

    #[test]
    fn only_what_is_all_in_the_drive_goes_to_the_trash_together() {
        let files = LoroDoc::new();
        let id = tree::mkdir(&files, None, "Songs").unwrap();
        let kept = Src::Tree {
            id: tree::id_string(id),
            hash: String::new(),
        };
        let kept = item("Songs", true, 0, kept);
        assert_eq!(tree_ids(std::slice::from_ref(&kept)), Some(vec![id]));
        assert_eq!(tree_ids(&[kept, on_disk("a.wav", false, "1")]), None);
        assert_eq!(tree_ids(&[]), None);
    }
}
