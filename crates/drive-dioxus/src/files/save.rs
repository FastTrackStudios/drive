//! "Save to Drive".

use dioxus::prelude::*;
use drive_files::adopt;

use super::SaveTo;
use super::look::{Handle, Look, focus, use_look};
use super::model::{self, Named, Row};
use super::row::{Rows, icon};
use super::sheet::{Act, Sheet, by_touch};

/// Choose a folder of the Drive and a name to save a file under.
///
/// ```ignore
/// SaveDialog { suggested: "Song.wav", on_save: move |to| { .. }, on_close: move |()| { .. } }
/// ```
///
/// The app takes the dialog off the page, both when it saves and when it is
/// closed.
#[component]
pub fn SaveDialog(
    /// The name to begin with. Its extension is kept, whatever is typed.
    #[props(into)]
    suggested: String,
    /// The files to show: extensions (`wav`) or Drive kinds (`audio`).
    /// Empty: every file.
    #[props(default)]
    kinds: Vec<String>,
    /// "Save to Drive" unless it says something else.
    #[props(into, default)]
    title: String,
    /// The folder to start in, as a path. Empty: where the last dialog was.
    #[props(default)]
    start: String,
    /// This computer's device id, when a Drive runs on it.
    #[props(default)]
    this_device: Option<String>,
    on_save: EventHandler<SaveTo>,
    on_close: EventHandler<()>,
) -> Element {
    let look = use_look(kinds, &start, this_device, false);
    let suggested = use_hook(|| CopyValue::new(suggested));
    let mut typed = use_signal(|| suggested.peek().clone());
    let mut naming = use_signal(|| false);
    let field: Handle = use_signal(|| None);
    let last: Handle = use_signal(|| None);

    // Begin in the name, ready to type over it up to its extension. On a
    // phone that would put a keyboard over the folders.
    use_effect(move || {
        if field.read().is_none() || look.list.read().is_none() {
            return;
        }
        if by_touch() {
            focus(look.list);
            return;
        }
        focus(field);
        let end = model::stem_units(&suggested.peek());
        let _ = document::eval(&format!(
            "const f=document.getElementById('dfd-name');if(f){{f.focus();f.setSelectionRange(0,{end});}}"
        ));
    });

    let named = use_memo(move || {
        model::named(
            &typed.read(),
            &suggested.peek(),
            &look.filter.read(),
            &look.entries.read(),
            look.folder.read().is_none(),
        )
    });
    let save = use_callback(move |_: ()| {
        if (look.loading)() {
            return;
        }
        let folder = model::path(&look.trail());
        let (name, replaces) = match named() {
            Named::New(name) => (name, None),
            Named::Replaces(e) => {
                let row = model::row(&e, &folder, &look.kinds.read());
                (row.name.clone(), Some(look.picked(&row)))
            }
            Named::No | Named::Taken(_) => return,
        };
        on_save.call(SaveTo {
            target: format!("drive:{}", adopt::join(&folder, &name)),
            folder,
            name,
            replaces,
        });
    });
    // With a folder chosen the button opens it, so nothing is ever saved
    // next to the folder it was meant for.
    let act = use_callback(move |_: ()| match folder_chosen(look) {
        Some(folder) => look.go(Some(folder.id)),
        None => save.call(()),
    });
    let enter = use_callback(move |_: ()| match folder_chosen(look) {
        Some(folder) => look.go(Some(folder.id)),
        None => focus(field),
    });
    // A file's name is the name to save under, in the folder it is in.
    let take = use_callback(move |row: Row| {
        if row.dir {
            return;
        }
        typed.set(row.name.clone());
        if (look.searching)() {
            look.go_to(row.id);
        }
    });
    let make = use_callback(move |name: String| {
        naming.set(false);
        match look.mkdir(&name) {
            Some(id) => {
                look.go(Some(id));
                if !by_touch() {
                    focus(field);
                }
            }
            None => focus(look.list),
        }
    });

    let named = named();
    let opens = folder_chosen(look).is_some();
    let saves = matches!(named, Named::New(_) | Named::Replaces(_)) && !(look.loading)();
    let label = match named {
        _ if opens => "Open",
        Named::Replaces(_) => "Replace",
        _ => "Save",
    };
    let bad = !typed.read().trim().is_empty() && named == Named::No;
    let title = if title.is_empty() {
        "Save to Drive".to_string()
    } else {
        title
    };

    rsx! {
        Sheet {
            look,
            title,
            last,
            on_new: move |()| naming.toggle(),
            on_enter: enter,
            on_close,
            if naming() {
                NewFolder {
                    look,
                    on_make: make,
                    on_cancel: move |()| {
                        naming.set(false);
                        focus(look.list);
                    },
                }
            }
            Rows {
                look,
                on_choose: take,
                on_open: move |_: Row| focus(field),
                on_enter: enter,
            }
            div { class: "dfd-foot",
                div { class: "dfd-as",
                    input {
                        id: "dfd-name",
                        class: if bad { "dfd-input bad" } else { "dfd-input" },
                        r#type: "text",
                        "aria-label": "Name",
                        "aria-invalid": bad.then_some("true"),
                        "enterkeyhint": "done",
                        autocomplete: "off",
                        spellcheck: "false",
                        value: "{typed}",
                        onmounted: move |e: MountedEvent| {
                            let mut field = field;
                            field.set(Some(e.data()));
                        },
                        onfocus: move |_| {
                            let mut chosen = look.chosen;
                            chosen.set(Vec::new());
                        },
                        oninput: move |e: FormEvent| typed.set(e.value()),
                        onkeydown: move |e: KeyboardEvent| on_name_key(&e, save),
                    }
                    div { class: "dfd-note", role: "status", "{named.note()}" }
                }
                button { class: "dfd-cancel", onclick: move |_| on_close.call(()), "Cancel" }
                Act { label: "{label}", ready: opens || saves, last, on_act: act }
            }
        }
    }
}

/// The folder that is chosen in the list, if one is.
fn folder_chosen(look: Look) -> Option<Row> {
    look.chosen_rows().into_iter().find(|r| r.dir)
}

/// A key pressed in a name field: Enter is `done`, Escape the dialog's.
fn on_name_key(e: &KeyboardEvent, done: Callback<()>) {
    let key = e.key().to_string();
    if key == "Escape" {
        return;
    }
    e.stop_propagation();
    if key == "Enter" && !e.is_composing() {
        e.prevent_default();
        done.call(());
    }
}

/// The line a new folder is named in, above the rows.
#[component]
fn NewFolder(look: Look, on_make: EventHandler<String>, on_cancel: EventHandler<()>) -> Element {
    let mut typed = use_signal(String::new);
    let name = use_memo(move || {
        let top = look.folder.read().is_none();
        model::folder_name(&typed.read(), &look.entries.read(), top)
    });
    let make = use_callback(move |_: ()| {
        if let Some(name) = name() {
            on_make.call(name);
        }
    });
    let ready = name.read().is_some();
    let bad = !ready && !typed.read().trim().is_empty();
    let picture = icon("Folder");
    rsx! {
        div { class: "dfd-make",
            img { class: "dfd-icon", src: "{picture}", alt: "" }
            input {
                class: if bad { "dfd-input bad" } else { "dfd-input" },
                r#type: "text",
                placeholder: "New folder",
                "aria-label": "Folder name",
                "aria-invalid": bad.then_some("true"),
                "enterkeyhint": "done",
                autocomplete: "off",
                spellcheck: "false",
                value: "{typed}",
                onmounted: move |e: MountedEvent| {
                    spawn(async move {
                        let _ = e.data().set_focus(true).await;
                    });
                },
                oninput: move |e: FormEvent| typed.set(e.value()),
                onkeydown: move |e: KeyboardEvent| {
                    if e.key() == Key::Named(NamedKey::Escape) {
                        e.stop_propagation();
                        on_cancel.call(());
                    } else {
                        on_name_key(&e, make);
                    }
                },
            }
            button { class: "dfd-cancel", onclick: move |_| on_cancel.call(()), "Cancel" }
            button {
                class: if ready { "dfd-act" } else { "dfd-act off" },
                "aria-disabled": "{!ready}",
                onclick: move |_| make.call(()),
                "Create"
            }
        }
    }
}
