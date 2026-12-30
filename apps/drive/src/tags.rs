//! Tags in the browser: a thing's tags and fields in the inspector (the
//! panel every app embeds, [`drive_dioxus::tags`]), the Tags place in the
//! sidebar (every tag, nested, with counts), a tag's things, the tag
//! manager, and the search box's tag language. The model is
//! [`drive_spine::tags`].

use std::collections::HashSet;

use dioxus::prelude::*;
use drive_dioxus::tags::{TagsPanel, Thing};
use drive_dioxus::{use_doc, use_docs, use_drive};
use drive_files::{files_doc, space_doc, tree};
use drive_spine as spine;
use drive_spine::kinds::Kinds;
use drive_spine::tags::query::{self, Search, Subject};
use drive_spine::tags::{self, Color, Library, NewTag, Tag, Target};

use crate::browser::{
    Item, Items, Place, Src, app_label, enc, get, hit_item, icon, online, tree_item, use_nav,
};

/// Tags' sheet, loaded once by the app (a sheet a component loads goes with it).
pub const STYLE: Asset = asset!("/assets/tags.css");

fn now() -> i64 {
    crate::host::now_ms() as i64
}

/// Who an edit is by: the signed-in person, or this browser's name.
fn me() -> String {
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

/// The inspector's Tags section for an item.
#[component]
pub fn ItemTags(space: String, item: Item) -> Element {
    let nav = use_nav();
    let Some(target) = target_of(&item) else {
        return rsx! {
            section { class: "isec",
                h4 { "Tags" }
                p { class: "hint",
                    if item.dir { "Folders on computers are not tagged yet: tag the files in them." } else { "This file has not been read yet; it can be tagged once its computer indexes it." }
                }
            }
        };
    };
    let note = match &target {
        Target::Content(_) if item.copies > 1 => Some(format!(
            "Tagged by content: the same tags show on all {} copies.",
            item.copies
        )),
        Target::Content(_) => {
            Some("Tagged by content: copies, moves and renames keep the tags.".to_string())
        }
        _ => None,
    };
    rsx! {
        section { class: "isec",
            h4 { "Tags" }
            TagsPanel {
                key: "{target.key()}",
                target: Thing::in_org(space, target),
                on_open: move |id: String| nav.go(Place::Tag(id)),
                note,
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
    let counts = lib.counts();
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
                            note: if count > 0 { count.to_string() } else { String::new() },
                            depth,
                        }
                    }
                }
            }
            crate::shell::PlaceRow { at: at(Place::Tags), label: "Manage tags", icon: "Collection" }
        }
    }
}

// ── results: a search or a tag ──────────────────────────────────────────

/// What the results are of.
#[derive(Clone, Debug, PartialEq)]
pub enum Wanted {
    /// The search box's text.
    Text(String),
    /// A tag and everything under it.
    Tag(String),
}

/// The search box: plain words search names as always; a search that
/// names a tag or uses the language (AND/OR/NOT, brackets, path:, kind:,
/// special:, a field) runs as a tag search.
#[component]
pub fn SearchView(space: String, q: String) -> Element {
    rsx! {
        Results { space, wanted: Wanted::Text(q) }
    }
}

/// Everything tagged with a tag, or a tag under it.
#[component]
pub fn TagView(space: String, id: String) -> Element {
    rsx! {
        Results { space, wanted: Wanted::Tag(id) }
    }
}

#[component]
fn Results(space: String, wanted: Wanted) -> Element {
    let nav = use_nav();
    let doc = use_doc(tags::tags_doc(&space));
    let spine_doc = use_doc(spine::SPINE);
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let docs = use_docs("");
    let lib = Library::load(&doc.loro());
    let kinds = Kinds::load(&spine_doc.loro());
    let parsed: Result<Option<Search>, String> = match &wanted {
        Wanted::Text(q) => Search::new(q, &lib).map_err(|e| e.message),
        Wanted::Tag(id) => Ok(Some(Search::for_tag(id, &lib))),
    };
    let search = parsed.clone().ok().flatten();
    // What to ask the node for: one name search for plain words (as the
    // box always did); otherwise the tagged files, and what names, path
    // pieces and kinds find.
    let mut asks: Vec<String> = Vec::new();
    let mut hashes: Vec<String> = Vec::new();
    if let Some(s) = &search {
        if let (true, Wanted::Text(q)) = (s.is_plain(), &wanted) {
            asks.push(format!("q={}&limit=200", enc(q.trim())));
        } else {
            let h = s.hints();
            if h.tagged {
                let targets = match &wanted {
                    Wanted::Tag(id) => lib.tagged(id),
                    Wanted::Text(_) => lib.targets().map(|(target, _)| target).collect(),
                };
                hashes = targets
                    .into_iter()
                    .filter_map(|target| match target {
                        Target::Content(hash)
                            if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) =>
                        {
                            Some(hash)
                        }
                        _ => None,
                    })
                    .collect();
                hashes.sort_unstable();
                hashes.dedup();
            }
            for w in h.words {
                asks.push(format!("q={}&limit=300", enc(&w)));
            }
            for k in h.kinds {
                let exts = query::kind_extensions(&kinds, &k).join(",");
                if !exts.is_empty() {
                    asks.push(format!("exts={}&limit=500", enc(&exts)));
                }
            }
        }
    }
    let key = asks.join("|");
    let sp = space.clone();
    let rows = use_resource(use_reactive!(|(sp, key, hashes)| async move {
        let mut out: Vec<serde_json::Value> = Vec::new();
        // The tagged contents go in the body: a tag can be on more files
        // than a URL can name.
        if !hashes.is_empty()
            && let Some(v) = post_search(&sp, &hashes).await
            && let Some(r) = v["results"].as_array()
        {
            out.extend(r.iter().cloned());
        }
        for ask in key.split('|').filter(|a| !a.is_empty()) {
            if let Some(v) = get(format!("/search?space={}&{ask}", enc(&sp))).await
                && let Some(r) = v["results"].as_array()
            {
                out.extend(r.iter().cloned());
            }
        }
        out
    }));
    let f = files.loro();
    let r = reg.loro();
    let up = online(&reg);
    let mut items: Vec<Item> = Vec::new();
    let mut projects: Vec<(String, String)> = Vec::new();
    if let Some(s) = &search {
        let hit = |item: &Item, path: &str| {
            let on = target_of(item).map(|t| lib.on(&t)).unwrap_or_default();
            let words = query::kind_words(&kinds, &item.kind);
            s.matches(&Subject {
                name: &item.name,
                path,
                kinds: &words,
                on: &on,
            })
        };
        for (p, e) in tree::files(&f) {
            if tree::in_trash(&f, e.id) {
                continue;
            }
            let it = tree_item(&e, &p, &r, &up, &kinds);
            if hit(&it, &p) {
                items.push(it);
            }
        }
        let mut seen = HashSet::new();
        for h in rows().unwrap_or_default() {
            let it = hit_item(&h, &kinds);
            let Src::Index { location, path, .. } = &it.src else {
                continue;
            };
            if !seen.insert(format!("{location}/{path}")) {
                continue;
            }
            let path = path.clone();
            if hit(&it, &path) {
                items.push(it);
            }
        }
        let regp = drive_files::projects::projects(&r);
        let all_docs = docs();
        for (t, _) in lib.targets() {
            match t {
                Target::Doc(id) => {
                    let kind = kinds.of_doc(&id).clone();
                    let info = all_docs.iter().find(|d| d.id == id);
                    let it = Item {
                        name: if kind.doc_prefix.is_empty() {
                            id.clone()
                        } else {
                            id.trim_start_matches(&kind.doc_prefix).replace('-', " ")
                        },
                        dir: false,
                        size: info.map_or(0, |i| i.bytes),
                        mtime: 0,
                        at: app_label(&kind.app),
                        online: true,
                        copies: 1,
                        kept: None,
                        available: None,
                        src: Src::Doc {
                            id: id.clone(),
                            peers: info.map_or(0, |i| i.peers),
                        },
                        kind,
                    };
                    if hit(&it, &id) {
                        items.push(it);
                    }
                }
                Target::Project(id) => {
                    if let Some(p) = regp.iter().find(|p| p.id == id) {
                        let on = lib.on(&Target::Project(id.clone()));
                        if s.matches(&Subject {
                            name: &p.name,
                            path: &p.name,
                            kinds: &[],
                            on: &on,
                        }) {
                            projects.push((p.id.clone(), p.name.clone()));
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let n = items.len() + projects.len();
    let tag_mode = search.as_ref().is_some_and(|s| !s.is_plain());
    let (title, ic) = match &wanted {
        Wanted::Text(q) => (format!("“{}”", q.trim()), "Search"),
        Wanted::Tag(id) => (lib.label(id), "Collection"),
    };
    let tag = match &wanted {
        Wanted::Tag(id) => lib.get(id).cloned(),
        _ => None,
    };
    let open = search.as_ref().is_some_and(|s| s.hints().open);
    rsx! {
        div { class: "viewhead",
            div { class: "kindtitle",
                if let Some(t) = &tag {
                    span { class: "tagdot big", style: chip_style(t) }
                } else {
                    img { src: icon(ic), alt: "" }
                }
                h1 { "{title}" }
                span { class: "count", "{n} found" }
                if tag_mode && matches!(wanted, Wanted::Text(_)) {
                    span { class: "chip tagmode", title: "Searching tags (see docs/tags.md)", "tag search" }
                }
            }
            if let Err(e) = &parsed {
                p { class: "searcherr", "{e}" }
            }
            if let Some(t) = &tag {
                if !t.parents.is_empty() || !lib.children(&t.id).is_empty() {
                    p { class: "hint taghier",
                        for p in t.parents.iter() {
                            {
                                let p = p.clone();
                                let label = lib.label(&p);
                                rsx! {
                                    button { key: "{p}", class: "taglink", onclick: move |_| nav.go(Place::Tag(p.clone())), "↑ {label}" }
                                }
                            }
                        }
                        for c in lib.children(&t.id) {
                            {
                                let c = c.id.clone();
                                let label = lib.label(&c);
                                rsx! {
                                    button { key: "{c}", class: "taglink", onclick: move |_| nav.go(Place::Tag(c.clone())), "↓ {label}" }
                                }
                            }
                        }
                    }
                }
            }
            if open {
                p { class: "hint", "NOT and special: look at the Drive and at tagged files; files on computers are otherwise found by their names, paths and kinds." }
            }
            if !projects.is_empty() {
                div { class: "tagprojects",
                    for (id , name) in projects {
                        button {
                            key: "{id}",
                            class: "chip",
                            onclick: move |_| nav.go(Place::Project(id.clone())),
                            "Project · {name}"
                        }
                    }
                }
            }
        }
        Items {
            items,
            show_at: true,
            empty: match &wanted {
                Wanted::Text(_) if parsed.is_err() => "Finish the search to see what it finds.".to_string(),
                Wanted::Text(_) => "Nothing found in the Drive or on any computer.".to_string(),
                Wanted::Tag(_) => "Nothing carries this tag yet. Pick a file and add it in the inspector.".to_string(),
            },
            loading: rows().is_none(),
        }
    }
}

// ── the tag manager ─────────────────────────────────────────────────────

/// Every tag: rename it, colour it, give it a shorthand, aliases, parents;
/// make it a category or hidden; delete it (after a confirmation).
#[component]
pub fn TagManager(space: String) -> Element {
    let doc = use_doc(tags::tags_doc(&space));
    let lib = Library::load(&doc.loro());
    let counts = lib.counts();
    let mut picked = use_signal(|| None::<String>);
    let mut draft = use_signal(String::new);
    let mut filter = use_signal(String::new);
    let by = me();
    let q = filter().to_lowercase();
    let list: Vec<Tag> = lib
        .all()
        .into_iter()
        .filter(|t| q.is_empty() || t.names().any(|n| n.to_lowercase().contains(&q)))
        .cloned()
        .collect();
    let cur = picked().and_then(|id| lib.get(&id).cloned());
    let editing = cur.is_some();
    rsx! {
        div { class: "pane wide tagmanager",
            div { class: "panehead",
                h1 { "Tags" }
                span { class: "count", "{lib.all().len()} tags" }
            }
            div { class: "capture",
                input {
                    placeholder: "New tag",
                    value: "{draft}",
                    oninput: move |e| draft.set(e.value()),
                    onkeydown: {
                        let (doc, by) = (doc.clone(), by.clone());
                        move |e: KeyboardEvent| {
                            let name = draft().trim().to_string();
                            if e.key().to_string() == "Enter" && !name.is_empty() {
                                let id = doc.edit(|d| tags::create(d, NewTag { name: &name, ..NewTag::default() }, &by, now()).ok());
                                draft.set(String::new());
                                picked.set(id);
                            }
                        }
                    },
                }
                input {
                    placeholder: "Filter",
                    value: "{filter}",
                    oninput: move |e| filter.set(e.value()),
                }
            }
            if !lib.broken().is_empty() {
                p { class: "searcherr",
                    "Two people put tags under each other at once; Drive ignores: "
                    {lib.broken().iter().map(|(c, p)| format!("{} under {}", lib.label(c), lib.label(p))).collect::<Vec<_>>().join(", ")}
                }
            }
            div { class: if editing { "tagmgr editing" } else { "tagmgr" },
                div { class: "taglist",
                    for t in list {
                        {
                            let id = t.id.clone();
                            let on = picked().as_deref() == Some(t.id.as_str());
                            let count = counts.get(&t.id).copied().unwrap_or(0);
                            let parents = t.parents.iter().map(|p| lib.label(p)).collect::<Vec<_>>().join(", ");
                            rsx! {
                                button {
                                    key: "{t.id}",
                                    class: if on { "tagrow on" } else { "tagrow" },
                                    onclick: move |_| picked.set(Some(id.clone())),
                                    span { class: "tagchip solo", style: chip_style(&t), span { class: "tagname", "{lib.label(&t.id)}" } }
                                    if !parents.is_empty() {
                                        span { class: "tagmeta", "under {parents}" }
                                    }
                                    if t.category {
                                        span { class: "chip", "category" }
                                    }
                                    if t.hidden {
                                        span { class: "chip", "hidden" }
                                    }
                                    span { class: "tagcount", "{count}" }
                                }
                            }
                        }
                    }
                }
                if let Some(t) = cur {
                    TagEditor { key: "{t.id}", space: space.clone(), id: t.id.clone(), on_done: move |_| picked.set(None) }
                }
            }
        }
    }
}

/// One edit of a tag, run when the person asks for it.
type TagEdit = Box<dyn FnOnce(&loro::LoroDoc) -> tags::Result<()>>;

#[component]
fn TagEditor(space: String, id: String, on_done: EventHandler<()>) -> Element {
    let nav = use_nav();
    let doc = use_doc(tags::tags_doc(&space));
    let lib = Library::load(&doc.loro());
    let mut alias = use_signal(String::new);
    let mut parent = use_signal(String::new);
    let mut problem = use_signal(String::new);
    let mut confirm = use_signal(|| false);
    let Some(t) = lib.get(&id).cloned() else {
        return rsx! {};
    };
    let count = lib.counts().get(&id).copied().unwrap_or(0);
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
    let first_parent = parent_choices.first().map(|p| p.0.clone());
    let id2 = id.clone();
    rsx! {
        div { class: "tageditor",
            div { class: "tagedhead",
                span { class: "tagchip solo", style: chip_style(&t), span { class: "tagname", "{lib.label(&id)}" } }
                button { class: "tagx", title: "Close", onclick: move |_| on_done.call(()), "✕" }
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
                span { "Shorthand" }
                input {
                    value: "{t.shorthand}",
                    placeholder: "dr",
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
                span { "Colour" }
                div { class: "swatches",
                    for c in Color::ALL {
                        {
                            let mut edit = edit.clone();
                            let id = id.clone();
                            rsx! {
                                button {
                                    key: "{c.id()}",
                                    class: if c == t.color { "swatch on" } else { "swatch" },
                                    style: "--tag: {c.hex()}",
                                    title: "{c.label()}",
                                    onclick: move |_| {
                                        let id = id.clone();
                                        edit(Box::new(move |d| tags::set_color(d, &id, c)));
                                    },
                                }
                            }
                        }
                    }
                }
            }
            div { class: "tagfield",
                span { "Aliases" }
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
                        placeholder: "+ alias",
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
                span { "Parents" }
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
                        placeholder: "+ parent",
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
                span { "Category: group the tags under it in the inspector" }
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
                span { "Hidden: things with it stay out of searches that do not name it" }
            }
            if !problem().is_empty() {
                p { class: "searcherr", "{problem}" }
            }
            div { class: "tagedacts",
                button { class: "primary ghost", onclick: move |_| nav.go(Place::Tag(id2.clone())), "Show {count} tagged" }
                if !t.builtin {
                    if confirm() {
                        button {
                            class: "primary tagdanger",
                            onclick: {
                                let mut edit = edit.clone();
                                let id = id.clone();
                                move |_| {
                                    let id = id.clone();
                                    edit(Box::new(move |d| tags::delete(d, &id)));
                                    confirm.set(false);
                                    on_done.call(());
                                }
                            },
                            if count > 0 { "Delete, and take it off {count}" } else { "Delete it" }
                        }
                        button { class: "primary ghost", onclick: move |_| confirm.set(false), "Keep it" }
                    } else {
                        button { class: "primary ghost tagdanger", onclick: move |_| confirm.set(true), "Delete…" }
                    }
                }
            }
        }
    }
}

/// Every indexed copy of these contents: one POST `/search`.
async fn post_search(space: &str, sampled: &[String]) -> Option<serde_json::Value> {
    let body = serde_json::json!({ "sampled": sampled, "limit": 1000 }).to_string();
    let (status, bytes) = crate::host::request(
        "POST",
        &format!("/search?space={}", enc(space)),
        Some("application/json"),
        Some(body.into_bytes()),
    )
    .await?;
    if !(200..300).contains(&status) {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_dioxus::tags::of_doc_id;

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
