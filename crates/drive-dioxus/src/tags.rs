//! The tags panel every app embeds: a thing's tags as coloured chips,
//! grouped under their category tags, an adder worked from the keyboard,
//! and its fields. Live and offline like any document; the model is
//! [`drive_spine::tags`], and Drive's own inspector is this same panel.
//!
//! ```ignore
//! let doc = use_doc("meals:plan");
//! rsx! { TagsPanel { target: tags::of_doc(&doc) } }
//! ```

use std::cell::RefCell;
use std::rc::Rc;

use dioxus::prelude::*;
use drive_client::loro::LoroDoc;
use drive_spine::tags::{self, Color, FieldKind, Library, NewTag, Target};

use crate::ui::AddPick;
use crate::{Doc, DocState, DriveCtx, Status, use_doc, use_drive};

fn now() -> i64 {
    crate::env::now_ms() as i64
}

/// Who an edit is by: the signed-in person, or this browser's name.
fn author(ctx: &DriveCtx) -> String {
    if ctx.who.is_empty() {
        ctx.me.peek().name.clone()
    } else {
        ctx.who.clone()
    }
}

// ── what the tags are on ────────────────────────────────────────────────

/// A thing with tags, and the org whose tags they are (each org keeps its
/// own). A [`Target`] alone is one of the app's org.
#[derive(Clone, Debug, PartialEq)]
pub struct Thing {
    /// Empty: the app's org.
    pub org: String,
    pub target: Target,
}

impl Thing {
    pub fn in_org(org: impl Into<String>, target: Target) -> Thing {
        Thing {
            org: org.into(),
            target,
        }
    }
}

impl From<Target> for Thing {
    fn from(target: Target) -> Thing {
        Thing::in_org("", target)
    }
}

/// An app's open document. Its tags are its own org's, whichever org the
/// app is in.
pub fn of_doc(doc: &Doc) -> Thing {
    of_doc_id(&doc.id)
}

/// A document by its full id (`home/meals:plan`), as [`Doc`] and
/// [`crate::use_docs_everywhere`] give it. Tags are kept under the id
/// within the org (`meals:plan`), which is how Drive looks them up.
pub fn of_doc_id(id: &str) -> Thing {
    let org = drive_proto::org_of(id).unwrap_or_default();
    let within = drive_proto::unqualify(org, id);
    Thing::in_org(org, Target::Doc(within.to_string()))
}

// ── what the panel says ─────────────────────────────────────────────────

/// What a panel can say of its thing now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Say {
    /// The org's tags are not this person's to read: nothing at all.
    Nothing,
    /// The tags have not arrived, and "no tags" could be wrong.
    Waiting,
    Tags,
}

/// `synced`, `restored` and `state` are the tags document's
/// ([`Doc::synced`], [`Doc::restored`], [`Doc::state`]). `known`: tags of
/// the thing are in this device's copy, or the panel has shown them before
/// (a connection that comes and goes does not take them away again).
fn say(synced: bool, restored: bool, known: bool, status: Status, state: &DocState) -> Say {
    match state {
        // Refused before it ever answered: the document itself, not an edit.
        DocState::Refused(_) if !synced => Say::Nothing,
        _ if synced || known => Say::Tags,
        // Nobody to wait for: this device's copy is what there is.
        _ if restored && status == Status::Offline => Say::Tags,
        _ => Say::Waiting,
    }
}

// ── what the adder does ─────────────────────────────────────────────────

/// How many tags the adder suggests at once.
const SUGGESTED: usize = 6;

/// One thing the adder offers for what is typed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Choice {
    /// A tag there is.
    Tag {
        id: String,
        label: String,
        color: Color,
    },
    /// No tag is called this: make it.
    Create(String),
}

/// What the adder offers for `typed`, best first: tags that are not `on`
/// the thing already, then making the tag when none is called exactly that.
fn choices(lib: &Library, typed: &str, on: &[String]) -> Vec<Choice> {
    let name = typed.trim();
    let mut offered: Vec<Choice> = lib
        .suggest(name)
        .into_iter()
        .filter(|t| !on.contains(&t.id))
        .take(SUGGESTED)
        .map(|t| Choice::Tag {
            id: t.id.clone(),
            label: lib.label(&t.id),
            color: t.color,
        })
        .collect();
    if !name.is_empty() && lib.resolve(name).is_empty() {
        offered.push(Choice::Create(name.to_string()));
    }
    offered
}

/// Put a choice on the thing, making the tag first when there is none.
pub(crate) fn put(
    doc: &LoroDoc,
    target: &Target,
    choice: &Choice,
    by: &str,
    now: i64,
) -> tags::Result<()> {
    let id = match choice {
        Choice::Tag { id, .. } => id.clone(),
        Choice::Create(name) => {
            let new = NewTag {
                name: name.as_str(),
                ..NewTag::default()
            };
            tags::create(doc, new, by, now)?
        }
    };
    tags::tag(doc, target, &id, by, now)
}

/// What a key does in the adder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Press {
    Close,
    /// Add the choice picked now.
    Add,
    /// Pick this one instead.
    Pick(usize),
    Nothing,
}

/// `key` pressed with `typed` in the field and the `picked` one of
/// `offered` choices marked: Enter adds it, or closes when nothing is
/// typed; the arrows go round; Escape closes.
fn press(key: &str, typed: &str, offered: usize, picked: usize) -> Press {
    match key {
        "Escape" => Press::Close,
        "Enter" if typed.trim().is_empty() => Press::Close,
        "Enter" if offered > 0 => Press::Add,
        "ArrowDown" if offered > 0 => Press::Pick((picked + 1) % offered),
        "ArrowUp" if offered > 0 => Press::Pick((picked + offered - 1) % offered),
        _ => Press::Nothing,
    }
}

// ── the look ────────────────────────────────────────────────────────────

/// A tag's colour comes in as `--tag`. The host app's own rules for
/// `button` and `input` are undone first; every piece is named under
/// `.dtg` so that its rule wins over both.
const CSS: &str = "
.dtg,.dtg *{box-sizing:border-box}
.dtg{display:flex;flex-direction:column;gap:8px;min-width:0;text-align:left;font:400 14px/1.45 var(--font,-apple-system,system-ui,sans-serif);color:var(--ink,#f4f4f5);color-scheme:dark}
.dtg button,.dtg input,.dtg textarea,.dtg select,.dtg p{margin:0;padding:0;border:0;border-radius:0;background:none;box-shadow:none;width:auto;height:auto;min-width:0;min-height:0;font:inherit;color:inherit;letter-spacing:normal;text-transform:none;text-align:left}
.dtg button,.dtg select{cursor:pointer}
.dtg button:focus-visible,.dtg select:focus-visible{outline:2px solid var(--accent,#2dd4bf);outline-offset:1px}
.dtg .dtg-wait{width:96px;height:28px;border-radius:14px;background:var(--surface-2,#1f1f23);opacity:0;animation:dtg-wait 6s ease .4s}
@keyframes dtg-wait{0%,100%{opacity:0}8%,85%{opacity:.7}}
.dtg .dtg-group{display:flex;flex-direction:column;gap:5px;min-width:0}
.dtg .dtg-cat{font-size:11px;font-weight:700;letter-spacing:.04em;text-transform:uppercase;overflow-wrap:anywhere;color:color-mix(in srgb,var(--tag,#52525b) 70%,white)}
.dtg .dtg-chips{display:flex;flex-wrap:wrap;align-items:center;gap:6px;min-width:0}
.dtg .dtg-chip{display:inline-flex;align-items:center;min-width:0;max-width:100%;height:28px;border-radius:14px;border:1px solid color-mix(in srgb,var(--tag,#52525b) 55%,transparent);background:color-mix(in srgb,var(--tag,#52525b) 26%,transparent);font-size:13px;font-weight:600}
.dtg .dtg-name{min-width:0;padding:0 4px 0 11px;line-height:26px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.dtg button.dtg-name:hover{text-decoration:underline}
.dtg .dtg-x{flex:none;width:26px;height:26px;border-radius:13px;text-align:center;font-size:15px;line-height:1;color:var(--ink-3,#8b8b94)}
.dtg .dtg-x:hover{color:var(--ink,#f4f4f5);background:rgba(255,255,255,.08)}
.dtg .dtg-add{align-self:flex-start;height:28px;max-width:100%;padding:0 12px;border:1px dashed var(--rule,#2b2b31);border-radius:14px;font-size:13px;color:var(--ink-2,#a1a1aa)}
.dtg .dtg-add:hover{color:var(--ink,#f4f4f5);border-color:var(--ink-3,#8b8b94)}
.dtg select.dtg-add{appearance:none}
.dtg .dtg-adder{display:flex;flex-direction:column;gap:4px;min-width:0}
.dtg .dtg-input{height:34px;padding:0 10px;border:1px solid var(--accent,#2dd4bf);border-radius:10px;background:var(--surface,#141417);outline:none;font-size:14px}
.dtg .dtg-suggest{display:flex;flex-direction:column;min-width:0;padding:4px;border:1px solid var(--rule,#2b2b31);border-radius:10px;background:var(--surface,#141417)}
.dtg .dtg-opt{display:flex;align-items:center;gap:8px;height:32px;padding:0 8px;border-radius:7px;font-size:13.5px;color:var(--ink-2,#a1a1aa)}
.dtg .dtg-opt.on,.dtg .dtg-opt:hover{background:var(--surface-2,#1f1f23);color:var(--ink,#f4f4f5)}
.dtg .dtg-dot{flex:none;width:10px;height:10px;border-radius:5px;background:var(--tag,#52525b)}
.dtg .dtg-label{min-width:0;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
.dtg .dtg-note{font-size:13px;color:var(--ink-3,#8b8b94)}
.dtg .dtg-field{display:flex;flex-direction:column;gap:3px;min-width:0}
.dtg .dtg-head{display:flex;align-items:center;justify-content:space-between;gap:6px}
.dtg .dtg-field-name{min-width:0;overflow-wrap:anywhere;font-size:12px;font-weight:600;color:var(--ink-3,#8b8b94)}
.dtg .dtg-val{width:100%;min-height:32px;padding:6px 9px;border:1px solid var(--rule,#2b2b31);border-radius:8px;background:var(--surface,#141417);outline:none;font-size:13.5px;resize:vertical}
.dtg .dtg-val:focus{border-color:var(--accent,#2dd4bf)}
.dtg .dtg-new{display:flex;flex-wrap:wrap;align-items:center;gap:6px;min-width:0}
.dtg .dtg-new .dtg-input{flex:1 1 120px}
.dtg .dtg-kind{height:34px;padding:0 6px;border:1px solid var(--rule,#2b2b31);border-radius:10px;background:var(--surface,#141417)}
.dtg .dtg-act{height:34px;padding:0 12px;border-radius:10px;font-size:13px;font-weight:650;color:var(--ink-2,#a1a1aa)}
.dtg .dtg-act.main{background:var(--surface-2,#1f1f23);color:var(--ink,#f4f4f5)}
.dtg .dtg-act:disabled{opacity:.45;cursor:default}
@media (pointer:coarse){
.dtg .dtg-chip,.dtg .dtg-wait{height:46px;border-radius:23px}
.dtg .dtg-name{line-height:44px}
.dtg .dtg-x{width:44px;height:44px;border-radius:22px;font-size:19px}
.dtg .dtg-add{height:44px;border-radius:22px;font-size:15px}
.dtg .dtg-input,.dtg .dtg-opt,.dtg .dtg-val,.dtg .dtg-kind,.dtg .dtg-act{min-height:44px;font-size:16px}
}
";

fn tint(color: Color) -> String {
    format!("--tag:{}", color.hex())
}

// ── the panel ───────────────────────────────────────────────────────────

/// A thing's tags, with a way to add and take off. Shows nothing to
/// someone who may not read the org's tags, and a quiet placeholder until
/// they have arrived.
#[component]
pub fn TagsPanel(
    /// What the tags are on: [`of_doc`], or any [`Target`].
    #[props(into)]
    target: Thing,
    /// Opens a tag, by its id, when its name is clicked (without it, the
    /// name is plain text).
    #[props(default)]
    on_open: Option<EventHandler<String>>,
    /// A line under the tags.
    #[props(default)]
    note: Option<String>,
    /// Show the thing's fields too, and a way to add them.
    #[props(default)]
    fields: bool,
) -> Element {
    let Thing { org, target } = target;
    let ctx = use_drive();
    let doc = use_doc(if org.is_empty() {
        tags::TAGS.to_string()
    } else {
        tags::tags_doc(&org)
    });
    let mut adding = use_signal(|| false);
    // The tags document it has shown.
    let shown = use_hook(|| Rc::new(RefCell::new(String::new())));
    let lib = Library::load(&doc.loro());
    let on = lib.on(&target);
    let known = !on.is_empty() || *shown.borrow() == doc.id;
    let says = say(
        doc.synced(),
        doc.restored(),
        known,
        (ctx.status)(),
        &doc.state(),
    );
    if says == Say::Nothing {
        return rsx! {};
    }
    if says == Say::Tags {
        *shown.borrow_mut() = doc.id.clone();
    }
    let by = author(&ctx);
    let groups = lib.grouped(&on.tag_ids());
    rsx! {
        document::Style { {CSS} }
        div { class: "dtg",
            if says == Say::Waiting {
                span { class: "dtg-wait", "aria-busy": "true" }
            } else {
                for (cat , ids) in groups {
                    div { key: "{cat.clone().unwrap_or_default()}", class: "dtg-group",
                        if let Some(c) = cat.as_ref().and_then(|c| lib.get(c)) {
                            span { class: "dtg-cat", style: tint(c.color), "{c.name}" }
                        }
                        div { class: "dtg-chips",
                            for id in ids {
                                {
                                    let (doc, target) = (doc.clone(), target.clone());
                                    let color = lib.get(&id).map(|t| t.color).unwrap_or_default();
                                    rsx! {
                                        Chip {
                                            key: "{id}",
                                            id: id.clone(),
                                            label: lib.label(&id),
                                            color,
                                            on_open,
                                            on_remove: move |id: String| {
                                                doc.edit(|d| tags::untag(d, &target, &id).ok());
                                            },
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if adding() {
                    Adder {
                        doc: doc.clone(),
                        target: target.clone(),
                        by: by.clone(),
                        on_close: move |_| adding.set(false),
                    }
                } else {
                    button {
                        class: "dtg-add",
                        r#type: "button",
                        onclick: move |_| adding.set(true),
                        "+ Tag"
                    }
                }
                if let Some(n) = note {
                    p { class: "dtg-note", "{n}" }
                }
                if fields {
                    Fields { doc: doc.clone(), target: target.clone(), by: by.clone() }
                }
            }
        }
    }
}

/// One tag on the thing: its name, and × to take it off.
#[component]
fn Chip(
    id: String,
    label: String,
    color: Color,
    on_open: Option<EventHandler<String>>,
    on_remove: EventHandler<String>,
) -> Element {
    let opens = id.clone();
    rsx! {
        span { class: "dtg-chip", style: tint(color),
            if let Some(open) = on_open {
                button {
                    class: "dtg-name",
                    r#type: "button",
                    title: "Everything tagged {label}",
                    onclick: move |_| open.call(opens.clone()),
                    "{label}"
                }
            } else {
                span { class: "dtg-name", title: "{label}", "{label}" }
            }
            button {
                class: "dtg-x",
                r#type: "button",
                title: "Remove {label}",
                "aria-label": "Remove {label}",
                onclick: move |_| on_remove.call(id.clone()),
                "×"
            }
        }
    }
}

/// Type a tag: Enter adds the top match (or makes the tag), Enter on
/// nothing closes, arrows pick another match, Escape or leaving the field
/// (a tap elsewhere, on a phone) closes.
#[component]
fn Adder(doc: Doc, target: Target, by: String, on_close: EventHandler<()>) -> Element {
    let mut text = use_signal(String::new);
    let mut pick = use_signal(|| 0usize);
    let lib = Library::load(&doc.loro());
    let offered = choices(&lib, &text(), &lib.on(&target).tag_ids());
    let picked = pick().min(offered.len().saturating_sub(1));
    let add = {
        let (doc, target, by) = (doc.clone(), target.clone(), by.clone());
        move |choice: &Choice| {
            doc.edit(|d| put(d, &target, choice, &by, now()).ok());
            text.set(String::new());
            pick.set(0);
        }
    };
    let (key_offered, mut key_add) = (offered.clone(), add.clone());
    rsx! {
        div { class: "dtg-adder",
            input {
                class: "dtg-input",
                placeholder: "Tag name, Enter to add",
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
                    let key = e.key().to_string();
                    // Enter would send a form the panel is in, and the
                    // arrows would move the cursor.
                    if matches!(key.as_str(), "Enter" | "ArrowDown" | "ArrowUp") {
                        e.prevent_default();
                    }
                    match press(&key, &text(), key_offered.len(), picked) {
                        Press::Close => on_close.call(()),
                        Press::Add => {
                            if let Some(choice) = key_offered.get(picked) {
                                key_add(choice);
                            }
                        }
                        Press::Pick(i) => pick.set(i),
                        Press::Nothing => {}
                    }
                },
            }
            if !offered.is_empty() {
                div { class: "dtg-suggest",
                    for (i , choice) in offered.into_iter().enumerate() {
                        {
                            let mut add = add.clone();
                            let (words, color) = match &choice {
                                Choice::Tag { label, color, .. } => (label.clone(), *color),
                                Choice::Create(name) => (format!("Create “{name}”"), Color::None),
                            };
                            rsx! {
                                button {
                                    key: "{i}",
                                    class: if i == picked { "dtg-opt on" } else { "dtg-opt" },
                                    r#type: "button",
                                    title: "{words}",
                                    onmousedown: move |e| e.prevent_default(),
                                    onclick: move |_| add(&choice),
                                    span { class: "dtg-dot", style: tint(color) }
                                    span { class: "dtg-label", "{words}" }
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
fn Fields(doc: Doc, target: Target, by: String) -> Element {
    let fields = Library::load(&doc.loro()).on(&target).fields;
    let mut custom = use_signal(String::new);
    let mut custom_kind = use_signal(|| FieldKind::Text);
    let mut naming = use_signal(|| false);
    let add = {
        let (doc, target, by) = (doc.clone(), target.clone(), by.clone());
        move |name: &str, kind: FieldKind| {
            doc.edit(|d| tags::add_field(d, &target, name, kind, "", &by, now()).ok());
        }
    };
    let mut add_named = {
        let add = add.clone();
        move || {
            let name = custom().trim().to_string();
            if !name.is_empty() {
                add(&name, custom_kind());
                custom.set(String::new());
                naming.set(false);
            }
        }
    };
    let mut enter = add_named.clone();
    rsx! {
        for f in fields {
            {
                let (doc, doc2, target, target2, by) = (doc.clone(), doc.clone(), target.clone(), target.clone(), by.clone());
                let (fid, fid2) = (f.id.clone(), f.id.clone());
                let save = move |v: String| {
                    doc.edit(|d| tags::set_field(d, &target, &fid, &v, &by, now()).ok());
                };
                rsx! {
                    div { key: "{f.id}", class: "dtg-field",
                        div { class: "dtg-head",
                            span { class: "dtg-field-name", "{f.name}" }
                            button {
                                class: "dtg-x",
                                r#type: "button",
                                title: "Remove {f.name}",
                                "aria-label": "Remove {f.name}",
                                onclick: move |_| {
                                    doc2.edit(|d| tags::remove_field(d, &target2, &fid2).ok());
                                },
                                "×"
                            }
                        }
                        match f.kind {
                            FieldKind::Multiline => rsx! {
                                textarea { class: "dtg-val", rows: 3, value: "{f.value}", onchange: move |e| save(e.value()) }
                            },
                            FieldKind::Date => rsx! {
                                input { class: "dtg-val", r#type: "date", value: "{f.value}", onchange: move |e| save(e.value()) }
                            },
                            FieldKind::DateTime => rsx! {
                                input { class: "dtg-val", r#type: "datetime-local", value: "{f.value}", onchange: move |e| save(e.value()) }
                            },
                            FieldKind::Text => rsx! {
                                input { class: "dtg-val", value: "{f.value}", onchange: move |e| save(e.value()) }
                            },
                        }
                    }
                }
            }
        }
        if naming() {
            div { class: "dtg-new",
                input {
                    class: "dtg-input",
                    placeholder: "Field name",
                    "aria-label": "Field name",
                    value: "{custom}",
                    autofocus: true,
                    oninput: move |e| custom.set(e.value()),
                    onkeydown: move |e: KeyboardEvent| {
                        match e.key().to_string().as_str() {
                            "Enter" => {
                                e.prevent_default();
                                enter();
                            }
                            "Escape" => naming.set(false),
                            _ => {}
                        }
                    },
                }
                select {
                    class: "dtg-kind",
                    "aria-label": "Kind of field",
                    onchange: move |e| custom_kind.set(FieldKind::parse(&e.value())),
                    for k in FieldKind::ALL {
                        option { key: "{k.id()}", value: "{k.id()}", selected: k == custom_kind(), "{k.label()}" }
                    }
                }
                // Buttons, not blur: the kind picker beside the name takes
                // the focus, and a phone has no Enter or Escape to press.
                button {
                    class: "dtg-act main",
                    r#type: "button",
                    disabled: custom().trim().is_empty(),
                    onclick: move |_| add_named(),
                    "Add"
                }
                button {
                    class: "dtg-act",
                    r#type: "button",
                    onclick: move |_| {
                        custom.set(String::new());
                        naming.set(false);
                    },
                    "Cancel"
                }
            }
        } else {
            AddPick {
                class: "dtg-add",
                prompt: "+ Field",
                on_pick: move |v: String| {
                    if v == "*" {
                        naming.set(true);
                    } else if let Some((name, kind)) = tags::templates().into_iter().find(|(n, _)| *n == v) {
                        add(name, kind);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn called(name: &str) -> Choice {
        Choice::Create(name.into())
    }

    /// The labels of what is offered, a new tag as `+name`.
    fn labels(offered: &[Choice]) -> Vec<String> {
        offered
            .iter()
            .map(|c| match c {
                Choice::Tag { label, .. } => label.clone(),
                Choice::Create(name) => format!("+{name}"),
            })
            .collect()
    }

    #[test]
    fn a_document_is_keyed_by_its_id_within_its_own_org() {
        let plan = of_doc_id("home/meals:plan");
        assert_eq!(plan.org, "home");
        assert_eq!(plan.target.key(), "doc:meals:plan");
        // Another org's document: that org's tags, not the app's.
        let lent = of_doc_id("next-door/studio:song:x");
        assert_eq!(lent.org, "next-door");
        assert_eq!(lent.target.key(), "doc:studio:song:x");
        // A slash inside a name is not an org.
        let odd = of_doc_id("home/studio:song:a/b");
        assert_eq!(odd.target.key(), "doc:studio:song:a/b");
        // A bare target is one of the app's org.
        assert_eq!(Thing::from(Target::File("1".into())).org, "");
    }

    #[test]
    fn the_adder_offers_the_best_matches_and_then_the_new_tag() {
        let doc = LoroDoc::new();
        let plan = Target::Doc("meals:plan".into());
        for name in [
            "Mix 1", "Mix 2", "Mix 3", "Mix 4", "Mix 5", "Mix 6", "Mix 7",
        ] {
            let other = Target::File("1".into());
            put(&doc, &other, &called(name), "a cook", 1).unwrap();
        }
        put(&doc, &plan, &called("Dinner"), "a cook", 2).unwrap();
        let lib = Library::load(&doc);
        let on = lib.on(&plan).tag_ids();

        assert!(choices(&lib, "  ", &on).is_empty(), "nothing typed");
        // Six of the seven, and the name as it was typed.
        assert_eq!(
            labels(&choices(&lib, " mix ", &on)),
            ["Mix 1", "Mix 2", "Mix 3", "Mix 4", "Mix 5", "Mix 6", "+mix"]
        );
        // A tag called exactly that is offered, not made again.
        assert_eq!(labels(&choices(&lib, "mix 7", &on)), ["Mix 7"]);
        // One already on it is neither offered nor made again.
        assert!(choices(&lib, "dinner", &on).is_empty());
        assert_eq!(labels(&choices(&lib, "din", &on)), ["+din"]);
    }

    #[test]
    fn a_choice_is_put_on_and_a_new_tag_made_only_once() {
        let doc = LoroDoc::new();
        let (plan, list) = (
            Target::Doc("meals:plan".into()),
            Target::Doc("meals:list".into()),
        );
        put(&doc, &plan, &called("Dinner"), "a cook", 1).unwrap();
        let again = choices(&Library::load(&doc), "din", &[]);
        put(&doc, &list, &again[0], "a guest", 2).unwrap();
        let lib = Library::load(&doc);
        assert_eq!(lib.on(&plan).tag_ids(), lib.on(&list).tag_ids());
        assert_eq!(lib.on(&list).tags[0].by, "a guest");
    }

    #[test]
    fn keys_add_pick_and_close() {
        assert_eq!(press("Enter", "din", 2, 1), Press::Add);
        assert_eq!(press("Enter", " ", 0, 0), Press::Close);
        // The name of a tag already on it: nothing to add, still open.
        assert_eq!(press("Enter", "dinner", 0, 0), Press::Nothing);
        assert_eq!(press("Escape", "din", 2, 0), Press::Close);
        assert_eq!(press("ArrowDown", "din", 2, 0), Press::Pick(1));
        assert_eq!(press("ArrowDown", "din", 2, 1), Press::Pick(0));
        assert_eq!(press("ArrowUp", "din", 2, 0), Press::Pick(1));
        assert_eq!(press("ArrowUp", "", 0, 0), Press::Nothing);
        assert_eq!(press("d", "", 0, 0), Press::Nothing);
    }

    #[test]
    fn no_tags_is_said_only_when_that_is_known() {
        use Status::{Connecting, Offline, Online};
        let wait = DocState::Pending;
        let refused = DocState::Refused("not allowed: home/drive:tags".into());
        // Asked, not answered.
        assert_eq!(say(false, false, false, Connecting, &wait), Say::Waiting);
        assert_eq!(say(false, true, false, Online, &wait), Say::Waiting);
        // This device's copy has some: shown at once.
        assert_eq!(say(false, true, true, Connecting, &wait), Say::Tags);
        // Offline, once this device's copy has been read.
        assert_eq!(say(false, false, false, Offline, &wait), Say::Waiting);
        assert_eq!(say(false, true, false, Offline, &wait), Say::Tags);
        assert_eq!(say(true, true, false, Online, &DocState::Saved), Say::Tags);
        // Not theirs to read, whatever an old copy says; but an edit
        // refused later does not hide the tags.
        assert_eq!(say(false, true, true, Online, &refused), Say::Nothing);
        assert_eq!(say(true, true, false, Online, &refused), Say::Tags);
    }
}
