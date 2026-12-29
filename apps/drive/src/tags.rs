//! Tags and fields in the browser: a thing's tags and fields in the
//! inspector (add a tag from the keyboard), the Tags place in the sidebar
//! (every tag, nested, with counts) and the tag manager. What a tag or a
//! search finds is [`crate::results`]; the model is [`drive_spine::tags`].

use std::collections::HashSet;

use app_shell::gestures::Detent;
use app_shell::ui::{Sheet, use_shell};
use dioxus::prelude::*;
use drive_dioxus::{use_doc, use_drive};
use drive_spine::tags::{self, Color, FieldKind, Library, NewTag, Tag, Target};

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
    let Some(target) = target_of(&item) else {
        return rsx! {};
    };
    rsx! {
        section { class: "isec",
            h4 { "Tags" }
            TargetTags { key: "{target.key()}", space, target, note: None }
        }
    }
}

/// A thing's tags (grouped by category), the keyboard adder, and its fields.
#[component]
pub fn TargetTags(space: String, target: Target, note: Option<String>) -> Element {
    let nav = use_nav();
    let doc = use_doc(tags::tags_doc(&space));
    let by = me();
    let lib = Library::load(&doc.loro());
    let on = lib.on(&target);
    let groups = lib.grouped(&on.tag_ids());
    let mut adding = use_signal(|| false);
    rsx! {
        div { class: "tagbox",
            for (cat , ids) in groups {
                div { key: "{cat.clone().unwrap_or_default()}", class: "taggroup",
                    if let Some(c) = cat.as_ref().and_then(|c| lib.get(c)) {
                        span { class: "tagcat", style: chip_style(c), "{c.name}" }
                    }
                    div { class: "tagchips",
                        for id in ids {
                            if let Some(t) = lib.get(&id) {
                                {
                                    let (doc, target, tid, tid2) = (doc.clone(), target.clone(), id.clone(), id.clone());
                                    let label = lib.label(&id);
                                    rsx! {
                                        span { key: "{id}", class: "tagchip", style: chip_style(t),
                                            button {
                                                class: "tagname",
                                                title: "Everything tagged {label}",
                                                onclick: move |_| nav.go(Place::Tag(tid2.clone())),
                                                "{label}"
                                            }
                                            button {
                                                class: "tagx",
                                                title: "Remove {label}",
                                                onclick: move |_| {
                                                    doc.edit(|d| tags::untag(d, &target, &tid).ok());
                                                },
                                                "×"
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if adding() {
                TagAdder {
                    space: space.clone(),
                    target: target.clone(),
                    on_close: move |_| adding.set(false),
                }
            } else {
                button { class: "tagadd", onclick: move |_| adding.set(true), "+ Tag" }
            }
            if let Some(n) = note {
                p { class: "hint", "{n}" }
            }
        }
        Fields { space, target, by }
    }
}

/// Type a tag: Enter adds the top match (or makes the tag), Enter on
/// nothing closes, arrows pick another match, Escape or leaving the field
/// (a tap elsewhere, on a phone) closes.
#[component]
fn TagAdder(space: String, target: Target, on_close: EventHandler<()>) -> Element {
    let doc = use_doc(tags::tags_doc(&space));
    let by = me();
    let mut text = use_signal(String::new);
    let mut pick = use_signal(|| 0usize);
    let lib = Library::load(&doc.loro());
    let on: HashSet<String> = lib.on(&target).tag_ids().into_iter().collect();
    let q = text();
    let matches: Vec<(String, String, Color)> = lib
        .suggest(&q)
        .into_iter()
        .filter(|t| !on.contains(&t.id))
        .take(6)
        .map(|t| (t.id.clone(), lib.label(&t.id), t.color))
        .collect();
    let exact = !lib.resolve(&q).is_empty();
    let create = !q.trim().is_empty() && !exact;
    let n = matches.len() + usize::from(create);
    let sel = if n == 0 { 0 } else { pick().min(n - 1) };
    let add = {
        let (doc, target, by) = (doc.clone(), target.clone(), by.clone());
        move |id: Option<String>, name: String| {
            doc.edit(|d| {
                let id = match id {
                    Some(id) => Some(id),
                    None => tags::create(
                        d,
                        NewTag {
                            name: &name,
                            ..NewTag::default()
                        },
                        &by,
                        now(),
                    )
                    .ok(),
                };
                if let Some(id) = id {
                    let _ = tags::tag(d, &target, &id, &by, now());
                }
            });
        }
    };
    let choices: Vec<(Option<String>, String)> = matches
        .iter()
        .map(|(id, label, _)| (Some(id.clone()), label.clone()))
        .chain(create.then(|| (None, q.trim().to_string())))
        .collect();
    let key_choices = choices.clone();
    let key_add = add.clone();
    rsx! {
        div { class: "tagadder",
            input {
                class: "taginput",
                placeholder: "Tag name",
                "aria-label": "Tag name",
                value: "{text}",
                autofocus: true,
                onmounted: move |e| async move {
                    let _ = e.set_focus(true).await;
                },
                oninput: move |e| {
                    text.set(e.value());
                    pick.set(0);
                },
                // The suggestions keep the focus here (their mousedown is
                // prevented), so this is a click or tap anywhere else.
                onblur: move |_| on_close.call(()),
                onkeydown: move |e: KeyboardEvent| {
                    match e.key().to_string().as_str() {
                        "Enter" => {
                            e.prevent_default();
                            if text().trim().is_empty() {
                                on_close.call(());
                            } else if let Some((id, name)) = key_choices.get(sel).cloned() {
                                key_add(id, name);
                                text.set(String::new());
                                pick.set(0);
                            }
                        }
                        "Escape" => on_close.call(()),
                        "ArrowDown" => {
                            e.prevent_default();
                            if n > 0 {
                                pick.set((sel + 1) % n);
                            }
                        }
                        "ArrowUp" => {
                            e.prevent_default();
                            if n > 0 {
                                pick.set((sel + n - 1) % n);
                            }
                        }
                        _ => {}
                    }
                },
            }
            if !choices.is_empty() {
                div { class: "tagsuggest",
                    for (i , (id , label)) in choices.into_iter().enumerate() {
                        {
                            let add = add.clone();
                            let colour = matches.get(i).map(|m| m.2).unwrap_or_default();
                            let new = id.is_none();
                            rsx! {
                                button {
                                    key: "{i}",
                                    class: if i == sel { "tagopt on" } else { "tagopt" },
                                    onmousedown: move |e| e.prevent_default(),
                                    onclick: move |_| {
                                        add(id.clone(), label.clone());
                                        text.set(String::new());
                                    },
                                    span { class: "tagdot", style: "--tag: {colour.hex()}" }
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
    }
}

/// A thing's fields: edit in place, add from a template or by name.
#[component]
fn Fields(space: String, target: Target, by: String) -> Element {
    let doc = use_doc(tags::tags_doc(&space));
    let lib = Library::load(&doc.loro());
    let fields = lib.on(&target).fields;
    let mut custom = use_signal(String::new);
    let mut custom_kind = use_signal(|| FieldKind::Text);
    let mut naming = use_signal(|| false);
    let add = {
        let (doc, target, by) = (doc.clone(), target.clone(), by.clone());
        move |name: String, kind: FieldKind| {
            doc.edit(|d| tags::add_field(d, &target, &name, kind, "", &by, now()).ok());
        }
    };
    rsx! {
        if !fields.is_empty() {
            div { class: "fields",
                for f in fields {
                    {
                        let (doc, doc2, target, target2, by) = (doc.clone(), doc.clone(), target.clone(), target.clone(), by.clone());
                        let (fid, fid2) = (f.id.clone(), f.id.clone());
                        let save = move |v: String| {
                            doc.edit(|d| tags::set_field(d, &target, &fid, &v, &by, now()).ok());
                        };
                        rsx! {
                            div { key: "{f.id}", class: "field",
                                div { class: "fieldhead",
                                    span { class: "fieldname", "{f.name}" }
                                    button {
                                        class: "tagx",
                                        title: "Remove {f.name}",
                                        onclick: move |_| {
                                            doc2.edit(|d| tags::remove_field(d, &target2, &fid2).ok());
                                        },
                                        "×"
                                    }
                                }
                                match f.kind {
                                    FieldKind::Multiline => rsx! {
                                        textarea { class: "fieldval", rows: 3, value: "{f.value}", onchange: move |e| save(e.value()) }
                                    },
                                    FieldKind::Date => rsx! {
                                        input { class: "fieldval", r#type: "date", value: "{f.value}", onchange: move |e| save(e.value()) }
                                    },
                                    FieldKind::DateTime => rsx! {
                                        input { class: "fieldval", r#type: "datetime-local", value: "{f.value}", onchange: move |e| save(e.value()) }
                                    },
                                    FieldKind::Text => rsx! {
                                        input { class: "fieldval", value: "{f.value}", onchange: move |e| save(e.value()) }
                                    },
                                }
                            }
                        }
                    }
                }
            }
        }
        if naming() {
            div { class: "fieldnew",
                input {
                    class: "taginput",
                    placeholder: "Field name",
                    value: "{custom}",
                    autofocus: true,
                    oninput: move |e| custom.set(e.value()),
                    onkeydown: {
                        let add = add.clone();
                        move |e: KeyboardEvent| {
                            let k = e.key().to_string();
                            if k == "Enter" && !custom().trim().is_empty() {
                                add(custom().trim().to_string(), custom_kind());
                                custom.set(String::new());
                                naming.set(false);
                            } else if k == "Escape" {
                                naming.set(false);
                            }
                        }
                    },
                }
                select {
                    class: "fieldkind",
                    onchange: move |e| custom_kind.set(FieldKind::parse(&e.value())),
                    for k in FieldKind::ALL {
                        option { key: "{k.id()}", value: "{k.id()}", selected: k == custom_kind(), "{k.label()}" }
                    }
                }
                // Buttons, not blur: the kind picker beside the name takes
                // the focus, and a phone has no Enter or Escape to press.
                button {
                    class: "primary ghost",
                    disabled: custom().trim().is_empty(),
                    onclick: {
                        let add = add.clone();
                        move |_| {
                            if !custom().trim().is_empty() {
                                add(custom().trim().to_string(), custom_kind());
                                custom.set(String::new());
                                naming.set(false);
                            }
                        }
                    },
                    "Add"
                }
                button {
                    class: "ghost",
                    onclick: move |_| {
                        custom.set(String::new());
                        naming.set(false);
                    },
                    "Cancel"
                }
            }
        } else {
            crate::shell::AddPick {
                class: "tagadd fieldpick",
                prompt: "+ Field",
                on_pick: {
                    let add = add.clone();
                    move |v: String| {
                        if v == "*" {
                            naming.set(true);
                        } else if let Some((n, k)) = tags::templates().into_iter().find(|(n, _)| *n == v) {
                            add(n.to_string(), k);
                        }
                    }
                },
                for (n , k) in tags::templates() {
                    option { key: "{n}", value: "{n}", "{n} · {k.label()}" }
                }
                option { value: "*", "Another name…" }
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
