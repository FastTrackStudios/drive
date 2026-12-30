//! Tags in the browser: a thing's tags and fields in the inspector (the
//! panel every app embeds, [`drive_dioxus::tags`]), the Tags place in the
//! sidebar (every tag, nested, with counts) and the tag manager. What a tag
//! or a search finds is [`crate::results`]; the model is
//! [`drive_spine::tags`].

use app_shell::gestures::Detent;
use app_shell::ui::{Sheet, use_shell};
use dioxus::prelude::*;
use drive_dioxus::tags::{TagsPanel, Thing};
use drive_dioxus::{use_doc, use_drive};
use drive_spine::tags::{self, Color, Library, NewTag, Tag, Target};

use crate::browser::{Item, Place, Src, use_nav};
use crate::common::{Nothing, Waiting, counted, undoable};
pub use crate::results::{SearchView, TagView};
use crate::results::{arrived, use_offline, use_tag_counts};

/// Tags' sheet, loaded once by the app (a sheet a component loads goes with it).
pub const STYLE: Asset = asset!("/assets/tags.css");

fn now() -> i64 {
    crate::host::now_ms() as i64
}

/// Who an edit is by: the signed-in person, or this browser's name.
pub fn me() -> String {
    let ctx = use_drive();
    if ctx.who.is_empty() {
        ctx.me.peek().name.clone()
    } else {
        ctx.who.clone()
    }
}

/// What a browser item is tagged as (`None`: it cannot be: a folder on a
/// computer, or a file not yet read).
pub fn target_of(item: &Item) -> Option<Target> {
    match &item.src {
        Src::Tree { id, .. } => Some(Target::File(id.clone())),
        Src::Index { sampled, .. } if !item.dir && !sampled.is_empty() => {
            Some(Target::Content(sampled.clone()))
        }
        Src::Index { .. } | Src::Browse { .. } | Src::Logical { .. } => None,
        Src::Doc { id, .. } => Some(Target::Doc(id.clone())),
    }
}

fn chip_style(t: &Tag) -> String {
    format!("--tag: {}", t.color.hex())
}

// ── a thing's tags and fields ───────────────────────────────────────────

/// The inspector's Tags section for an item that can have tags.
#[component]
pub fn ItemTags(space: String, item: Item) -> Element {
    let nav = use_nav();
    let Some(target) = target_of(&item) else {
        return rsx! {};
    };
    rsx! {
        section { class: "isec",
            h4 { "Tags" }
            TagsPanel {
                key: "{target.key()}",
                target: Thing::in_org(space, target),
                on_open: move |id: String| nav.go(Place::Tag(id)),
                fields: true,
            }
        }
    }
}

// ── the sidebar ─────────────────────────────────────────────────────────

/// The Tags place: every tag, nested by parent, with how many things carry
/// it (or a tag under it).
#[component]
pub fn SidebarTags(space: String) -> Element {
    let doc = use_doc(tags::tags_doc(&space));
    let lib = Library::load(&doc.loro());
    let counts = use_tag_counts(&space, &lib);
    let mut rows: Vec<(usize, Tag)> = Vec::new();
    fn walk(
        lib: &Library,
        t: &Tag,
        depth: usize,
        path: &mut Vec<String>,
        rows: &mut Vec<(usize, Tag)>,
    ) {
        rows.push((depth, t.clone()));
        if path.contains(&t.id) || depth > 6 {
            return;
        }
        path.push(t.id.clone());
        for c in lib.children(&t.id) {
            walk(lib, c, depth + 1, path, rows);
        }
        path.pop();
    }
    for r in lib.roots() {
        walk(&lib, r, 0, &mut Vec::new(), &mut rows);
    }
    let at = |place: Place| crate::nav::At {
        place,
        within: None,
    };
    rsx! {
        app_shell::ui::SidebarSection { title: "Tags",
            for (i , (depth , t)) in rows.into_iter().enumerate() {
                {
                    let count = counts.get(&t.id).copied().unwrap_or(0);
                    rsx! {
                        crate::shell::PlaceRow {
                            key: "{i}-{t.id}",
                            at: at(Place::Tag(t.id.clone())),
                            label: t.name.clone(),
                            color: t.color.hex(),
                            note: if count > 0 { crate::common::number(count) } else { String::new() },
                            depth,
                        }
                    }
                }
            }
            crate::shell::PlaceRow { at: at(Place::Tags), label: "Manage tags", icon: "Collection" }
        }
    }
}

// ── the tag manager ─────────────────────────────────────────────────────

/// The window's width from which a tag is edited beside the list.
const BESIDE: f64 = 1024.0;
/// More tags than this get a field to find one.
const FEW: usize = 8;

/// Every tag: open its files, make a new one, change or delete one.
#[component]
pub fn TagManager(space: String) -> Element {
    let shell = use_shell();
    let nav = use_nav();
    let doc = use_doc(tags::tags_doc(&space));
    let ready = arrived(&doc, use_offline());
    let lib = Library::load(&doc.loro());
    let counts = use_tag_counts(&space, &lib);
    let mut picked = use_signal(|| None::<String>);
    let mut adding = use_signal(|| false);
    let mut filter = use_signal(String::new);
    let q = filter().trim().to_lowercase();
    let list: Vec<Tag> = lib
        .all()
        .into_iter()
        .filter(|t| q.is_empty() || t.names().any(|n| n.to_lowercase().contains(&q)))
        .cloned()
        .collect();
    let total = lib.all().len();
    let cur = picked().filter(|id| lib.get(id).is_some());
    // Beside the list where there is room for both, else a sheet over it.
    let beside = shell.viewport().0 >= BESIDE;
    let split = beside && cur.is_some();
    rsx! {
        div { class: "pane wide tagmanager",
            div { class: "panehead",
                h1 { "Tags" }
                if ready {
                    span { class: "count", {counted(total, "tag")} }
                }
                button { class: "primary", onclick: move |_| adding.set(true), "New tag" }
            }
            if ready && total > FEW {
                input {
                    class: "tagfind",
                    r#type: "search",
                    placeholder: "Find a tag",
                    "aria-label": "Find a tag",
                    value: "{filter}",
                    oninput: move |e| filter.set(e.value()),
                }
            }
            if ready && !lib.broken().is_empty() {
                p { class: "searcherr",
                    {lib.broken().iter().map(|(c, p)| format!("{} and {} are each in the other; Drive leaves {} out of {}.", lib.label(c), lib.label(p), lib.label(c), lib.label(p))).collect::<Vec<_>>().join(" ")}
                }
            }
            if !ready {
                Waiting {}
            } else if list.is_empty() {
                Nothing { icon: "Search", words: "No tag named “{filter().trim()}”",
                    button { class: "primary ghost", onclick: move |_| filter.set(String::new()), "Clear" }
                }
            } else {
                div { class: if split { "tagmgr editing" } else { "tagmgr" },
                    div { class: "taglist",
                        for t in list {
                            {
                                let (open, edit) = (t.id.clone(), t.id.clone());
                                let on = split && cur.as_deref() == Some(t.id.as_str());
                                let count = counts.get(&t.id).copied().unwrap_or(0);
                                let label = lib.label(&t.id);
                                let mut about: Vec<String> = t.parents.iter().map(|p| format!("in {}", lib.label(p))).collect();
                                if t.hidden {
                                    about.push("hidden".to_string());
                                }
                                let about = about.join(", ");
                                rsx! {
                                    div { key: "{t.id}", class: if on { "tagrow on" } else { "tagrow" },
                                        button { class: "tagopen", onclick: move |_| nav.go(Place::Tag(open.clone())),
                                            span { class: "tagchip solo", style: chip_style(&t), span { class: "tagname", "{label}" } }
                                            span { class: "tagmeta", "{about}" }
                                            if count > 0 {
                                                span { class: "tagcount", {crate::common::number(count)} }
                                            }
                                        }
                                        button {
                                            class: "tagedit",
                                            "aria-label": "Edit {label}",
                                            onclick: move |_| picked.set(Some(edit.clone())),
                                            "Edit"
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(id) = cur.clone().filter(|_| beside) {
                        TagEditor { key: "{id}", space: space.clone(), id: id.clone(), insheet: false, on_done: move |()| picked.set(None) }
                    }
                }
            }
        }
        Sheet {
            open: adding(),
            title: "New tag",
            detent: Detent::Fit,
            detents: vec![Detent::Fit],
            render: {
                let space = space.clone();
                Callback::new(move |()| rsx! {
                    NewTagForm { space: space.clone(), on_done: move |()| adding.set(false) }
                })
            },
            on_close: move |()| adding.set(false),
        }
        Sheet {
            open: cur.is_some() && !beside,
            title: "Edit tag",
            detent: Detent::Large,
            detents: vec![Detent::Large],
            render: {
                let (space, id) = (space.clone(), cur.clone().unwrap_or_default());
                Callback::new(move |()| rsx! {
                    TagEditor { space: space.clone(), id: id.clone(), insheet: true, on_done: move |()| picked.set(None) }
                })
            },
            on_close: move |()| picked.set(None),
        }
    }
}

/// A new tag: its name and its color.
#[component]
fn NewTagForm(space: String, on_done: EventHandler<()>) -> Element {
    let doc = use_doc(tags::tags_doc(&space));
    let lib = Library::load(&doc.loro());
    let by = me();
    let mut name = use_signal(String::new);
    // A color of its own to start with: the next of the palette.
    let mut color = use_signal(|| Color::ALL[1 + lib.all().len() % (Color::ALL.len() - 1)]);
    let typed = name().trim().to_string();
    let same = typed.to_lowercase();
    let taken = !typed.is_empty() && lib.all().into_iter().any(|t| t.name.to_lowercase() == same);
    let add = move || {
        let name = name.peek().trim().to_string();
        if name.is_empty() || taken {
            return;
        }
        let new = NewTag {
            name: &name,
            color: *color.peek(),
            ..NewTag::default()
        };
        if doc.edit(|d| tags::create(d, new, &by, now()).is_ok()) {
            on_done.call(());
        }
    };
    let enter = add.clone();
    rsx! {
        div { class: "tagnew",
            input {
                class: "tagnewname",
                placeholder: "Name",
                "aria-label": "Name",
                value: "{name}",
                onmounted: move |e| async move {
                    let _ = e.set_focus(true).await;
                },
                oninput: move |e| name.set(e.value()),
                onkeydown: move |e: KeyboardEvent| {
                    if e.key().to_string() == "Enter" {
                        e.prevent_default();
                        enter();
                    }
                },
            }
            Swatches { color: color(), on_pick: move |c: Color| color.set(c) }
            if taken {
                p { class: "searcherr", "There is already a tag named “{typed}”" }
            }
            button { class: "primary", disabled: typed.is_empty() || taken, onclick: move |_| add(), "Add tag" }
        }
    }
}

/// The palette, with the color it is now.
#[component]
fn Swatches(color: Color, on_pick: EventHandler<Color>) -> Element {
    rsx! {
        div { class: "swatches", role: "radiogroup", "aria-label": "Color",
            for c in Color::ALL {
                button {
                    key: "{c.id()}",
                    class: if c == color { "swatch on" } else { "swatch" },
                    style: "--tag: {c.hex()}",
                    role: "radio",
                    "aria-checked": if c == color { "true" } else { "false" },
                    "aria-label": c.label(),
                    title: c.label(),
                    onclick: move |_| on_pick.call(c),
                }
            }
        }
    }
}

/// One edit of a tag, run when the person asks for it.
type TagEdit = Box<dyn FnOnce(&loro::LoroDoc) -> tags::Result<()>>;

/// A tag's name, color, other names and where it belongs; each change is
/// kept at once.
#[component]
fn TagEditor(
    space: String,
    id: String,
    /// Drawn in a sheet, which has a head of its own.
    insheet: bool,
    on_done: EventHandler<()>,
) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let doc = use_doc(tags::tags_doc(&space));
    let lib = Library::load(&doc.loro());
    let mut alias = use_signal(String::new);
    let mut parent = use_signal(String::new);
    let mut problem = use_signal(String::new);
    let counts = use_tag_counts(&space, &lib);
    let Some(t) = lib.get(&id).cloned() else {
        return rsx! {};
    };
    let count = counts.get(&id).copied().unwrap_or(0);
    let files = lib
        .tagged(&id)
        .iter()
        .all(|t| matches!(t, Target::File(_) | Target::Content(_)));
    let things = counted(count, if files { "file" } else { "item" });
    let edit = {
        let doc = doc.clone();
        move |f: TagEdit| match doc.edit(f) {
            Ok(()) => problem.set(String::new()),
            Err(e) => problem.set(e.to_string()),
        }
    };
    let parent_choices: Vec<(String, String)> = lib
        .suggest(&parent())
        .into_iter()
        .filter(|p| {
            p.id != id && !t.parents.contains(&p.id) && !lib.descendants(&id).contains(&p.id)
        })
        .take(5)
        .map(|p| (p.id.clone(), lib.label(&p.id)))
        .collect();
    // What is on a tag under it stays tagged so: not counted as its own.
    let alone = lib.children(&id).is_empty();
    // Gone at once, with everything it was on; Undo puts it all back.
    let remove = {
        let (doc, id, label, things) = (doc.clone(), id.clone(), lib.label(&id), things.clone());
        move |_| match doc.edit(|d| tags::take_away(d, &id)) {
            Ok(gone) => {
                on_done.call(());
                let said = if count > 0 && alone {
                    format!("Deleted “{label}”, it was on {things}")
                } else {
                    format!("Deleted “{label}”")
                };
                let doc = doc.clone();
                undoable(shell, said, move |()| {
                    doc.edit(|d| gone.put_back(d).ok());
                });
            }
            Err(e) => problem.set(e.to_string()),
        }
    };
    let first_parent = parent_choices.first().map(|p| p.0.clone());
    let id2 = id.clone();
    rsx! {
        div { class: if insheet { "tageditor insheet" } else { "tageditor" },
            div { class: "tagedhead",
                span { class: "tagchip solo", style: chip_style(&t), span { class: "tagname", "{lib.label(&id)}" } }
                if !insheet {
                    button { class: "tagx", title: "Close", "aria-label": "Close", onclick: move |_| on_done.call(()), "✕" }
                }
            }
            label { class: "tagfield",
                span { "Name" }
                input {
                    value: "{t.name}",
                    onchange: {
                        let mut edit = edit.clone();
                        let id = id.clone();
                        move |e: FormEvent| {
                            let v = e.value();
                            let id = id.clone();
                            edit(Box::new(move |d| tags::rename(d, &id, &v)));
                        }
                    },
                }
            }
            label { class: "tagfield",
                span { "Short name" }
                input {
                    value: "{t.shorthand}",
                    onchange: {
                        let mut edit = edit.clone();
                        let id = id.clone();
                        move |e: FormEvent| {
                            let v = e.value();
                            let id = id.clone();
                            edit(Box::new(move |d| tags::set_shorthand(d, &id, &v)));
                        }
                    },
                }
            }
            div { class: "tagfield",
                span { "Color" }
                Swatches {
                    color: t.color,
                    on_pick: {
                        let mut edit = edit.clone();
                        let id = id.clone();
                        move |c: Color| {
                            let id = id.clone();
                            edit(Box::new(move |d| tags::set_color(d, &id, c)));
                        }
                    },
                }
            }
            div { class: "tagfield",
                span { "Other names" }
                div { class: "tagchips",
                    for a in t.aliases.iter() {
                        {
                            let mut edit = edit.clone();
                            let (id, a2) = (id.clone(), a.clone());
                            rsx! {
                                span { key: "{a}", class: "tagchip plain",
                                    span { class: "tagname", "{a}" }
                                    button {
                                        class: "tagx",
                                        "aria-label": "Remove {a}",
                                        onclick: move |_| {
                                            let (id, a2) = (id.clone(), a2.clone());
                                            edit(Box::new(move |d| tags::remove_alias(d, &id, &a2)));
                                        },
                                        "×"
                                    }
                                }
                            }
                        }
                    }
                    input {
                        class: "taginput small",
                        placeholder: "Add a name",
                        "aria-label": "Add a name",
                        value: "{alias}",
                        oninput: move |e| alias.set(e.value()),
                        onkeydown: {
                            let mut edit = edit.clone();
                            let id = id.clone();
                            move |e: KeyboardEvent| {
                                if e.key().to_string() == "Enter" && !alias().trim().is_empty() {
                                    let (id, a) = (id.clone(), alias());
                                    edit(Box::new(move |d| tags::add_alias(d, &id, &a)));
                                    alias.set(String::new());
                                }
                            }
                        },
                    }
                }
            }
            div { class: "tagfield",
                span { "In" }
                div { class: "tagchips",
                    for p in t.parents.iter() {
                        if let Some(pt) = lib.get(p) {
                            {
                                let mut edit = edit.clone();
                                let (id, p2) = (id.clone(), p.clone());
                                rsx! {
                                    span { key: "{p}", class: "tagchip", style: chip_style(pt),
                                        span { class: "tagname", "{lib.label(p)}" }
                                        button {
                                            class: "tagx",
                                            "aria-label": "Remove {lib.label(p)}",
                                            onclick: move |_| {
                                                let (id, p2) = (id.clone(), p2.clone());
                                                edit(Box::new(move |d| tags::remove_parent(d, &id, &p2)));
                                            },
                                            "×"
                                        }
                                    }
                                }
                            }
                        }
                    }
                    input {
                        class: "taginput small",
                        placeholder: "Add a tag",
                        "aria-label": "Put it in a tag",
                        value: "{parent}",
                        oninput: move |e| parent.set(e.value()),
                        onkeydown: {
                            let mut edit = edit.clone();
                            let id = id.clone();
                            let first = first_parent.clone();
                            let any = lib.resolve(&parent());
                            move |e: KeyboardEvent| {
                                if e.key().to_string() != "Enter" {
                                    return;
                                }
                                // A name typed exactly wins (a tag that would make a
                                // cycle is then refused with the reason); otherwise
                                // the top suggestion, which never makes one.
                                let target = any.first().cloned().or_else(|| first.clone());
                                if let Some(p) = target {
                                    let id = id.clone();
                                    edit(Box::new(move |d| tags::add_parent(d, &id, &p)));
                                    parent.set(String::new());
                                }
                            }
                        },
                    }
                }
                if !parent().trim().is_empty() && !parent_choices.is_empty() {
                    div { class: "tagsuggest inline",
                        for (pid , label) in parent_choices {
                            {
                                let mut edit = edit.clone();
                                let id = id.clone();
                                rsx! {
                                    button {
                                        key: "{pid}",
                                        class: "tagopt",
                                        onclick: move |_| {
                                            let (id, pid) = (id.clone(), pid.clone());
                                            edit(Box::new(move |d| tags::add_parent(d, &id, &pid)));
                                            parent.set(String::new());
                                        },
                                        "{label}"
                                    }
                                }
                            }
                        }
                    }
                }
            }
            label { class: "tagcheck",
                input {
                    r#type: "checkbox",
                    checked: t.category,
                    onchange: {
                        let mut edit = edit.clone();
                        let id = id.clone();
                        move |e: FormEvent| {
                            let (id, on) = (id.clone(), e.checked());
                            edit(Box::new(move |d| tags::set_category(d, &id, on)));
                        }
                    },
                }
                span { "A heading for the tags in it" }
            }
            label { class: "tagcheck",
                input {
                    r#type: "checkbox",
                    checked: t.hidden,
                    onchange: {
                        let mut edit = edit.clone();
                        let id = id.clone();
                        move |e: FormEvent| {
                            let (id, on) = (id.clone(), e.checked());
                            edit(Box::new(move |d| tags::set_hidden(d, &id, on)));
                        }
                    },
                }
                span { "Keep its files out of other searches" }
            }
            if !problem().is_empty() {
                p { class: "searcherr", "{problem}" }
            }
            div { class: "tagedacts",
                if count > 0 {
                    button { class: "primary ghost", onclick: move |_| nav.go(Place::Tag(id2.clone())), "Show {things}" }
                }
                if !t.builtin {
                    button { class: "primary ghost tagdanger", onclick: remove, "Delete" }
                }
                if insheet {
                    button { class: "primary", onclick: move |_| on_done.call(()), "Done" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_dioxus::tags::of_doc_id;
    use drive_spine::kinds::Kinds;

    /// The inspector and the panel inside a document's own app read and
    /// write one key (drive#24).
    #[test]
    fn a_document_is_tagged_here_as_in_its_own_app() {
        let kinds = Kinds::load(&loro::LoroDoc::new());
        // As the browser lists it: its id within the org.
        let item = Item {
            name: "plan".into(),
            dir: false,
            size: 0,
            mtime: 0,
            kind: kinds.of_doc("meals:plan").clone(),
            src: Src::Doc {
                id: "meals:plan".into(),
                peers: 0,
            },
            at: String::new(),
            online: true,
            copies: 1,
            kept: None,
            available: None,
        };
        let here = target_of(&item).map(|t| Thing::in_org("home", t));
        assert_eq!(here, Some(of_doc_id("home/meals:plan")));
    }
}
