//! Notes: a collaborative text editor. Everyone types into the same
//! Loro text; each person's caret shows to the others, live.

use std::cmp::Reverse;
use std::collections::HashMap;

use app_shell::ui::{FormFactor, IconView, icons, use_shell};
use dioxus::prelude::*;
use drive_dioxus::loro::{
    LoroDoc, LoroText, LoroValue, ValueOrContainer,
    cursor::{Cursor, PosType, Side},
};
use drive_dioxus::text::set_text;
use drive_dioxus::ui::{Avatars, DocStatus};
use drive_dioxus::{Presence, use_doc, use_docs, use_drive};

use crate::common::{counted, number, undoable};
use crate::day::{NothingIn, TRASH, entered, short};
use crate::nav::{Nav, Place, use_nav};

const NOTE_PREFIX: &str = "drive:note:";

/// Whether the document `id` (within its org) is a note.
pub fn is_note(id: &str) -> bool {
    id.starts_with(NOTE_PREFIX)
}

// ── what a note is ──────────────────────────────────────────────────────

/// What the list shows of a note.
#[derive(Clone, Debug, PartialEq)]
struct Glance {
    title: String,
    /// The first line under it.
    says: String,
    /// When it was last changed (ms; 0: not known).
    when: i64,
    deleted: bool,
    /// Nothing is written in it (one opened and left again).
    blank: bool,
}

/// How a note is called, and the first line of its text after that: its
/// title, or its first words when it has none.
fn headline(doc: &LoroDoc) -> (String, String) {
    let title = doc.get_text("title").to_string();
    let body = doc.get_text("body").to_string();
    let mut lines = body.lines().map(str::trim).filter(|l| !l.is_empty());
    let cut = |l: &str| l.chars().take(120).collect::<String>();
    let title = match title.trim() {
        "" => lines.next().map(cut),
        t => Some(t.to_string()),
    };
    let says = lines.next().map(cut).unwrap_or_default();
    (title.unwrap_or_else(|| "Untitled".to_string()), says)
}

/// A note's name, for the top bar.
pub fn name_of(doc: &LoroDoc) -> String {
    headline(doc).0
}

fn is_blank(doc: &LoroDoc) -> bool {
    doc.get_text("title").is_empty() && doc.get_text("body").is_empty()
}

/// Whether the note was deleted. Its text stays, so it can be put back:
/// `meta.deleted` is when it went (ms), 0 once it is back.
fn is_deleted(doc: &LoroDoc) -> bool {
    matches!(
        doc.get_map("meta").get("deleted"),
        Some(ValueOrContainer::Value(LoroValue::I64(at))) if at > 0
    )
}

fn set_deleted(doc: &LoroDoc, on: bool) {
    let at = if on { crate::host::now_ms() as i64 } else { 0 };
    let _ = doc.get_map("meta").insert("deleted", at);
}

/// When the note was last changed, by anybody (ms; 0: not known).
fn last_changed(doc: &LoroDoc) -> i64 {
    doc.oplog_frontiers()
        .iter()
        .filter_map(|id| doc.get_change(id))
        .map(|c| c.timestamp * 1000)
        .max()
        .unwrap_or(0)
}

fn glance(doc: &LoroDoc) -> Glance {
    let (title, says) = headline(doc);
    Glance {
        title,
        says,
        when: last_changed(doc),
        deleted: is_deleted(doc),
        blank: is_blank(doc),
    }
}

/// The note made here last: while nothing is in it, it is on top of the
/// list and has the caret in its title.
static MADE: GlobalSignal<Option<String>> = Signal::global(|| None);

/// A new note, open. Nothing is kept of it until something is written.
pub fn new_note(nav: Nav) {
    let id = format!("{NOTE_PREFIX}{}", (crate::host::random() * 1e9) as u64);
    *MADE.write() = Some(id.clone());
    nav.go_home(Place::Note(id));
}

// ── the list ────────────────────────────────────────────────────────────

/// The notes, the last changed first, and the open one beside them; on a
/// phone the list, or the open one as a page of its own.
#[component]
pub fn Notes(open: Option<String>) -> Element {
    let ctx = use_drive();
    let nav = use_nav();
    let phone = use_shell().form() == FormFactor::Phone;
    let docs = use_docs(NOTE_PREFIX);
    // Each row knows its note and tells here what is in it.
    let glances = use_signal(HashMap::<String, Glance>::new);
    let mut bin = use_signal(|| false);
    let made = MADE();
    // The one beside the list while none was picked: it stays, whatever
    // others change meanwhile.
    let beside = use_signal(|| None::<String>);

    let read = glances.read();
    let mut ids: Vec<String> = docs.read().iter().map(|d| d.id.clone()).collect();
    if let Some(id) = &open
        && !ids.contains(id)
    {
        ids.push(id.clone());
    }
    ids.sort_by_cached_key(|id| {
        let when = match read.get(id) {
            Some(g) if !g.blank => g.when,
            _ if made.as_ref() == Some(id) => i64::MAX,
            _ => 0,
        };
        (Reverse(when), id.clone())
    });
    let deleted = ids
        .iter()
        .filter(|id| read.get(*id).is_some_and(|g| g.deleted && !g.blank))
        .count();
    let in_bin = bin() && deleted > 0;
    let listed = |id: &String| {
        read.get(id)
            .is_some_and(|g| g.deleted == in_bin && (!g.blank || open.as_ref() == Some(id)))
    };
    let shown: Vec<String> = ids.iter().filter(|id| listed(id)).cloned().collect();
    let answered = ctx.drive.is_listed(&ctx.qualify(NOTE_PREFIX))
        && ids.iter().all(|id| read.contains_key(id));
    let current = open.clone().or_else(|| {
        if phone {
            return None;
        }
        beside()
            .filter(|id| shown.contains(id))
            .or_else(|| shown.first().filter(|_| answered).cloned())
    });
    use_effect(use_reactive!(|current| {
        let mut beside = beside;
        if *beside.peek() != current {
            beside.set(current);
        }
    }));
    // None deleted any more: the next one that is does not open the list
    // of them by itself.
    use_effect(use_reactive!(|deleted| {
        if deleted == 0 && *bin.peek() {
            bin.set(false);
        }
    }));
    let page = phone && open.is_some();
    rsx! {
        section { class: "pane daypage notes",
            if !page {
                div { class: "panehead",
                    h1 { if in_bin { "Deleted notes" } else { "Notes" } }
                    button {
                        class: "primary",
                        onclick: move |_| {
                            bin.set(false);
                            new_note(nav);
                        },
                        "New note"
                    }
                }
                if shown.is_empty() && current.is_none() {
                    NothingIn { icon: "Text_txt", words: "No notes", answered }
                }
            }
            div { class: "notegrid",
                if !page {
                    div { class: "noteside",
                        ul { class: if shown.is_empty() { "notelist bare" } else { "notelist" },
                            for id in ids.iter() {
                                NoteRow {
                                    key: "{id}",
                                    id: id.clone(),
                                    glance: read.get(id).filter(|_| listed(id)).cloned(),
                                    on: current.as_ref() == Some(id),
                                    glances,
                                }
                            }
                        }
                        if deleted > 0 {
                            button {
                                class: "notebin",
                                onclick: move |_| {
                                    bin.set(!in_bin);
                                    nav.go(Place::Notes);
                                },
                                if in_bin {
                                    IconView { icon: icons::ARROW_LEFT, size: 15.0 }
                                    "Notes"
                                } else {
                                    IconView { icon: TRASH, size: 15.0 }
                                    "Deleted"
                                    span { "{number(deleted)}" }
                                }
                            }
                        }
                    }
                }
                if let Some(id) = current.clone() {
                    Editor {
                        key: "{id}",
                        id: id.clone(),
                        made: made.as_ref() == Some(&id),
                        phone,
                    }
                }
            }
        }
    }
}

/// A note in the list. It keeps the note open and says in `glances` what
/// is in it, also while it is not on show itself (`glance` is `None`).
#[component]
fn NoteRow(
    id: String,
    glance: Option<Glance>,
    on: bool,
    glances: Signal<HashMap<String, Glance>>,
) -> Element {
    let nav = use_nav();
    let doc = use_doc(id.clone());
    use_effect({
        let (doc, id) = (doc.clone(), id.clone());
        move || {
            let mut glances = glances;
            let now = self::glance(&doc.loro());
            let arrived = doc.synced() || !now.blank;
            if arrived && glances.peek().get(&id) != Some(&now) {
                glances.write().insert(id.clone(), now);
            }
        }
    });
    let Some(g) = glance else {
        return rsx! {};
    };
    // Everyone with the list open has each note open; who writes in one
    // has a caret in it.
    let busy = doc.others().iter().any(|p| caret_of(p).is_some());
    rsx! {
        li {
            button {
                class: if on { "noterow on" } else { "noterow" },
                "aria-current": if on { "true" } else { "false" },
                onclick: move |_| nav.go(Place::Note(id.clone())),
                span { class: "notename",
                    span { "{g.title}" }
                    if busy {
                        span { class: "live", title: "Someone is writing in it" }
                    }
                }
                span { class: "notesays",
                    if g.when > 0 {
                        b { "{crate::browser::date(g.when)}" }
                    }
                    "{g.says}"
                }
            }
        }
    }
}

// ── the open note ───────────────────────────────────────────────────────

fn textarea_cursor(text: &LoroText, offset: usize) -> Option<Cursor> {
    let position = text.convert_pos(offset, PosType::Utf16, PosType::Event)?;
    text.get_cursor(position, Side::Middle)
}

fn textarea_offset(doc: &LoroDoc, cursor: &Cursor) -> Option<usize> {
    let position = doc.get_cursor_pos(cursor).ok()?.current.pos;
    doc.get_text("body")
        .convert_pos(position, PosType::Event, PosType::Utf16)
}

fn caret_index(text: &LoroText, offset: usize) -> Option<usize> {
    text.convert_pos(
        offset.min(text.len_utf16()),
        PosType::Utf16,
        PosType::Unicode,
    )
}

/// The caret of each other person, from their presence.
fn caret_of(p: &Presence) -> Option<usize> {
    p.data
        .get("caret")
        .and_then(|c| c.as_u64())
        .map(|c| c as usize)
}

/// On a phone the open note is a page of its own: back to the list.
#[component]
fn BackToNotes() -> Element {
    let nav = use_nav();
    rsx! {
        button { class: "noteback", onclick: move |_| nav.back_to(Place::Notes),
            IconView { icon: icons::ARROW_LEFT, size: 18.0 }
            "Notes"
        }
    }
}

/// A note, open: its state and what can be done with it, its title, its
/// text, everyone's caret in it.
#[component]
fn Editor(
    id: String,
    /// Just made here: the caret goes to its title.
    made: bool,
    phone: bool,
) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let doc = use_doc(id.clone());
    let loro = doc.loro();
    let title = loro.get_text("title").to_string();
    let body_text = loro.get_text("body");
    let body = body_text.to_string();
    let others = doc.others();
    // Where my caret is, as a Loro cursor: it stays put as others type.
    let mut mine = use_signal(|| None::<(Cursor, Cursor)>);
    let area_id = format!("note-{}", id.replace(':', "-"));

    // After the text changes, put my caret back where its cursor now is.
    let restore_doc = doc.clone();
    let restore_id = area_id.clone();
    use_effect(move || {
        let _ = restore_doc.rev();
        if let Some((a, b)) = mine.peek().clone() {
            let d = restore_doc.peek();
            if let (Some(a), Some(b)) = (textarea_offset(&d, &a), textarea_offset(&d, &b)) {
                let id_js = serde_json::to_string(&restore_id).unwrap_or_else(|_| "\"\"".into());
                let js = format!(
                    "const e=document.getElementById({id_js}); if (e && document.activeElement===e) e.setSelectionRange({},{});",
                    a, b
                );
                document::eval(&js);
            }
        }
    });

    // Read my selection from the textarea, keep it as cursors, tell others.
    let track = {
        let doc = doc.clone();
        let area_id = area_id.clone();
        move || {
            let doc = doc.clone();
            let area_id = area_id.clone();
            spawn(async move {
                let id_js = serde_json::to_string(&area_id).unwrap_or_else(|_| "\"\"".into());
                let js = format!(
                    "const e=document.getElementById({id_js}); return e ? [e.selectionStart, e.selectionEnd] : [0,0];"
                );
                if let Ok(v) = document::eval(&js).await
                    && let Some(arr) = v.as_array()
                {
                    let a = arr.first().and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                    let b = arr.get(1).and_then(|x| x.as_u64()).unwrap_or(0) as usize;
                    let text = doc.peek().get_text("body");
                    if let (Some(ca), Some(cb)) =
                        (textarea_cursor(&text, a), textarea_cursor(&text, b))
                    {
                        mine.set(Some((ca, cb)));
                    }
                    // Presence uses the textarea's UTF-16 offset across clients.
                    doc.set_presence(&serde_json::json!({ "caret": b }));
                }
            });
        }
    };

    // The text with a marker at each other person's caret.
    let mut marks: Vec<(usize, Presence)> = others
        .iter()
        .filter_map(|p| caret_index(&body_text, caret_of(p)?).map(|c| (c, p.clone())))
        .collect();
    marks.sort_by_key(|m| m.0);
    let chars: Vec<char> = body.chars().collect();
    let mut pieces: Vec<(String, Option<Presence>)> = Vec::new();
    let mut at = 0;
    for (c, p) in marks {
        let c = c.min(chars.len());
        if c > at {
            pieces.push((chars[at..c].iter().collect(), None));
            at = c;
        }
        pieces.push((String::new(), Some(p)));
    }
    pieces.push((chars[at.min(chars.len())..].iter().collect(), None));

    let words = body.split_whitespace().count();
    let blank = title.is_empty() && body.is_empty();
    if blank && !made && !doc.synced() {
        return rsx! {
            div { class: "noteopen",
                if phone {
                    div { class: "notebar", BackToNotes {} }
                }
                NothingIn { icon: "Text_txt", words: "", answered: false }
            }
        };
    }
    let gone = is_deleted(&loro);
    let delete = {
        let (doc, name) = (doc.clone(), name_of(&loro));
        move |_: MouseEvent| {
            nav.back_to(Place::Notes);
            if blank {
                return;
            }
            doc.edit(|d| set_deleted(d, true));
            let doc = doc.clone();
            undoable(shell, format!("Deleted: {}", short(&name)), move |()| {
                doc.edit(|d| set_deleted(d, false));
            });
        }
    };
    let put_back = {
        let doc = doc.clone();
        move |_: MouseEvent| doc.edit(|d| set_deleted(d, false))
    };
    let to_text = {
        let id_js = serde_json::to_string(&area_id).unwrap_or_else(|_| "\"\"".into());
        format!("document.getElementById({id_js})?.focus()")
    };
    rsx! {
        div { class: "noteopen",
            div { class: "notebar",
                if phone {
                    BackToNotes {}
                }
                if !blank {
                    span { class: "notestate",
                        DocStatus { doc: doc.clone() }
                        if words > 0 {
                            span { class: "notecount", "{counted(words, \"word\")}" }
                        }
                    }
                }
                div { class: "noteacts",
                    if others.iter().any(|p| caret_of(p).is_some()) {
                        Avatars { doc: doc.clone() }
                    }
                    if gone {
                        button { class: "primary ghost", onclick: put_back, "Put back" }
                    } else {
                        button { class: "daymore", title: "Delete", onclick: delete,
                            IconView { icon: TRASH, size: 17.0 }
                        }
                    }
                }
            }
            // Typed over the same words, so a long title wraps.
            div { class: "notepage",
                div { class: "notetitle mirror", aria_hidden: "true", "{title}\u{200b}" }
                textarea {
                    class: "notetitle",
                    "aria-label": "Title",
                    placeholder: "Title",
                    rows: "1",
                    "enterkeyhint": "next",
                    readonly: gone,
                    value: "{title}",
                    onmounted: move |e: MountedEvent| async move {
                        if made && blank {
                            let _ = e.data().set_focus(true).await;
                        }
                    },
                    oninput: {
                        let doc = doc.clone();
                        move |e: FormEvent| {
                            let v = e.value().replace(['\r', '\n'], " ");
                            doc.edit(|d: &LoroDoc| set_text(&d.get_text("title"), &v));
                        }
                    },
                    onkeydown: move |e: KeyboardEvent| {
                        if entered(&e) {
                            e.prevent_default();
                            crate::host::eval(&to_text);
                        }
                    },
                }
            }
            div { class: "notepage",
                div { class: "notetext mirror", aria_hidden: "true",
                    for (i , (text , who)) in pieces.into_iter().enumerate() {
                        if let Some(p) = who {
                            span { key: "{i}", class: "caret", style: "--h:{p.hue}",
                                span { class: "caretname", "{p.name}" }
                            }
                        } else {
                            span { key: "{i}", "{text}" }
                        }
                    }
                    "\u{200b}"
                }
                textarea {
                    id: "{area_id}",
                    class: "notetext",
                    "aria-label": "Text",
                    readonly: gone,
                    value: "{body}",
                    placeholder: "Write something",
                    spellcheck: "false",
                    oninput: {
                        let doc = doc.clone();
                        let track = track.clone();
                        move |e: FormEvent| {
                            let v = e.value();
                            doc.edit(|d: &LoroDoc| set_text(&d.get_text("body"), &v));
                            track();
                        }
                    },
                    onkeyup: {
                        let track = track.clone();
                        move |_| track()
                    },
                    onclick: {
                        let track = track.clone();
                        move |_| track()
                    },
                    onfocus: {
                        let track = track.clone();
                        move |_| track()
                    },
                    // Not writing here any more: the others see no caret.
                    onblur: {
                        let doc = doc.clone();
                        move |_| doc.set_presence(&serde_json::json!({}))
                    },
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_is_called_by_its_title_or_its_first_words() {
        let doc = LoroDoc::new();
        assert_eq!(headline(&doc), ("Untitled".into(), String::new()));
        assert!(is_blank(&doc));
        doc.get_text("body")
            .insert(0, "\n  Set list  \n\nTwo new songs\n")
            .unwrap();
        assert!(!is_blank(&doc));
        assert_eq!(headline(&doc), ("Set list".into(), "Two new songs".into()));
        doc.get_text("title").insert(0, "Spring").unwrap();
        assert_eq!(headline(&doc), ("Spring".into(), "Set list".into()));
    }

    #[test]
    fn a_deleted_note_comes_back_as_it_was() {
        let doc = LoroDoc::new();
        doc.get_text("body").insert(0, "Keep me").unwrap();
        assert!(!is_deleted(&doc), "one from before there was a mark");
        set_deleted(&doc, true);
        assert!(is_deleted(&doc));
        set_deleted(&doc, false);
        assert!(!is_deleted(&doc));
        assert_eq!(doc.get_text("body").to_string(), "Keep me");
    }

    #[test]
    fn peer_caret_after_emoji_marks_the_next_character() {
        let doc = LoroDoc::new();
        let text = doc.get_text("body");
        text.insert(0, "a😀bc").unwrap();
        assert_eq!(caret_index(&text, 3), Some(2));
    }

    #[test]
    fn textarea_cursor_after_emoji_stays_before_the_next_character() {
        let doc = LoroDoc::new();
        let text = doc.get_text("body");
        text.insert(0, "a😀bc").unwrap();
        let captured = textarea_cursor(&text, 3).unwrap();
        let expected = text.get_cursor(2, Side::Middle).unwrap();
        assert_eq!(
            doc.get_cursor_pos(&captured).unwrap().current.pos,
            doc.get_cursor_pos(&expected).unwrap().current.pos
        );
        assert_eq!(textarea_offset(&doc, &expected), Some(3));
    }
}
