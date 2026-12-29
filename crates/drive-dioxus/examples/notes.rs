//! Notes: a whole small app on Drive, to copy from. What each part does is
//! in docs/apps/integrate.md.
//!
//! ```text
//! # in a browser, served by a node (scripts/dev.sh)
//! dx build -p drive-dioxus --example notes --platform web --features web,files
//! # in a window, with the files of the Drive scripts/dev.sh runs here
//! eval "$(scripts/dev.sh env)"
//! cargo run -p drive-dioxus --example notes --features native,local
//! ```

use dioxus::prelude::*;
use drive_dioxus::comments::CommentsPanel;
use drive_dioxus::files::{OpenDialog, Picked, SaveDialog, SaveTo, use_node_files};
use drive_dioxus::loro::{LoroDoc, LoroValue};
use drive_dioxus::tags::{TagsPanel, of_doc};
use drive_dioxus::text::set_text;
use drive_dioxus::ui::{Avatars, DocStatus};
use drive_dioxus::{DriveProvider, Kind, env, use_doc, use_docs};
use drive_spine::comments::Target;
use drive_spine::schema::{set_title, title};

/// Every note's id starts with this: the app's name, what it is, then its
/// own part.
const NOTE: &str = "notes:note:";

fn main() {
    dioxus::launch(App);
}

#[component]
fn App() -> Element {
    // How Drive lists the notes: their name, icon, and where one opens.
    let note = Kind {
        id: "notes.note".into(),
        name: "Note".into(),
        icon: "Document".into(),
        app: "notes".into(),
        doc_prefix: NOTE.into(),
        open: "/notes/?note={id}".into(),
        open_native: "notes://open/{org}/{id}".into(),
        ..Kind::default()
    };
    rsx! {
        document::Style { {CSS} }
        DriveProvider { kinds: vec![note], Notes {} }
    }
}

/// The list, and the open note beside it (over it on a phone).
#[component]
fn Notes() -> Element {
    let notes = use_docs(NOTE);
    // The note a link opened the app with.
    let mut chosen = use_signal(|| env::query_param(&env::search(), "note"));
    let mut making = move || chosen.set(Some(env::random_hex32()));
    let list = notes();
    if list.is_empty() && chosen.read().is_none() {
        return rsx! {
            main { class: "first",
                button { class: "main", onclick: move |_| making(), "New note" }
            }
        };
    }
    // With room for both, the first note is open until one is chosen.
    let first = list.first().map(|n| n.id.replacen(NOTE, "", 1));
    let shown = chosen().or(first);
    rsx! {
        main { class: if chosen.read().is_some() { "chosen" } else { "" },
            nav {
                button { class: "main", onclick: move |_| making(), "New note" }
                for info in list {
                    {
                        let id = info.id.replacen(NOTE, "", 1);
                        let this = id.clone();
                        rsx! {
                            button {
                                key: "{id}",
                                class: if shown.as_deref() == Some(&*id) { "on" } else { "" },
                                onclick: move |_| chosen.set(Some(this.clone())),
                                if info.title.is_empty() { "Untitled" } else { "{info.title}" }
                            }
                        }
                    }
                }
            }
            if let Some(id) = shown {
                Note { key: "{id}", id, on_back: move |()| chosen.set(None) }
            }
        }
    }
}

/// Which dialog is up.
#[derive(Clone, Copy, PartialEq)]
enum Up {
    Nothing,
    Open,
    Save,
}

#[component]
fn Note(id: String, on_back: EventHandler<()>) -> Element {
    // The document: opened, kept on this device, live with everybody else's.
    let doc = use_doc(format!("{NOTE}{id}"));
    let d = doc.loro();
    let name = title(&d).unwrap_or_default();
    let text = d.get_text("text").to_string();

    // The title as it is typed: a title is kept without the space at its
    // end, which the next word still needs.
    let mut typing = use_signal(|| None::<String>);
    let mut up = use_signal(|| Up::Nothing);
    let mut kept = use_signal(|| None::<Result<String, String>>);
    let node = use_node_files();
    let this = use_this_device();
    let file_name = match name.trim() {
        "" => "Note".to_string(),
        name => name.replace('/', "-"),
    };
    let words = format!("# {name}\n\n{text}\n");

    rsx! {
        article {
            header {
                button { class: "back", "aria-label": "Notes", onclick: move |_| on_back.call(()), "‹" }
                input {
                    "aria-label": "Title",
                    placeholder: "Title",
                    value: typing().unwrap_or(name),
                    oninput: {
                        let doc = doc.clone();
                        // The title Drive lists the note under.
                        move |e: FormEvent| {
                            typing.set(Some(e.value()));
                            doc.edit(|d| set_title(d, &e.value()));
                        }
                    },
                    onblur: move |_| typing.set(None),
                }
                DocStatus { doc: doc.clone() }
                Avatars { doc: doc.clone() }
            }
            textarea {
                "aria-label": "Text",
                value: "{text}",
                oninput: {
                    let doc = doc.clone();
                    // The smallest change that makes the text read so: two
                    // people writing at once keep both.
                    move |e: FormEvent| doc.edit(|d| set_text(&d.get_text("text"), &e.value()))
                },
            }
            aside {
                for (target , name) in files(&d) {
                    File { key: "{target}", target, name }
                }
                div { class: "acts",
                    button { onclick: move |_| up.set(Up::Open), "Open from Drive" }
                    button { onclick: move |_| up.set(Up::Save), "Save to Drive" }
                }
                match kept() {
                    Some(Ok(target)) => rsx! { WhereSaved { target } },
                    Some(Err(why)) => rsx! { p { class: "why", role: "status", "{why}" } },
                    None => rsx! {},
                }
                TagsPanel { target: of_doc(&doc) }
                CommentsPanel { target: Target::Doc(format!("{NOTE}{id}")) }
            }
        }
        match up() {
            Up::Nothing => rsx! {},
            Up::Open => rsx! {
                OpenDialog {
                    many: true,
                    this_device: this.clone(),
                    on_pick: {
                        let doc = doc.clone();
                        move |picked: Vec<Picked>| {
                            up.set(Up::Nothing);
                            doc.edit(|d| picked.iter().for_each(|f| add_file(d, f)));
                        }
                    },
                    on_close: move |()| up.set(Up::Nothing),
                }
            },
            Up::Save => rsx! {
                SaveDialog {
                    suggested: "{file_name}.md",
                    this_device: this.clone(),
                    on_save: move |to: SaveTo| {
                        up.set(Up::Nothing);
                        let (node, words) = (node.clone(), words.clone());
                        spawn(async move { kept.set(Some(here::save(node, to, words).await)) });
                    },
                    on_close: move |()| up.set(Up::Nothing),
                }
            },
        }
    }
}

/// The files a note goes with: what to open them by, and their names.
fn files(d: &LoroDoc) -> Vec<(String, String)> {
    let mut all = Vec::new();
    d.get_map("files").for_each(|target, name| {
        if let Some(LoroValue::String(name)) = name.into_value().ok().as_ref() {
            all.push((target.to_string(), name.to_string()));
        }
    });
    all.sort();
    all
}

fn add_file(d: &LoroDoc, file: &Picked) {
    let _ = d.get_map("files").insert(&file.target, file.name.as_str());
}

use here::{File, WhereSaved, use_this_device};

/// With a Drive on this computer: files are paths on its disk, wherever in
/// the Drive they are.
#[cfg(all(feature = "local", not(target_arch = "wasm32")))]
mod here {
    use drive_dioxus::files::{NodeFiles, SaveStatus};
    use drive_dioxus::local::{self, FileWait, SaveAs, use_file, use_saved};

    use super::*;

    pub fn use_this_device() -> Option<String> {
        local::use_this_device()
    }

    /// One file, held here for as long as it shows; until it is here, how
    /// far it is.
    #[component]
    pub fn File(target: String, name: String) -> Element {
        let file = use_file(target);
        rsx! {
            div { class: "file",
                if let Some(here) = file.ready() {
                    span { title: "{here.path.display()}", "{name}" }
                } else {
                    FileWait { file, name }
                }
            }
        }
    }

    /// Write the file somewhere of our own, then hand it to the Drive,
    /// which works offline too.
    pub async fn save(_: NodeFiles, to: SaveTo, words: String) -> Result<String, String> {
        let mine = std::env::temp_dir().join(format!("note-{}.md", env::random_hex32()));
        std::fs::write(&mine, words).map_err(|e| e.to_string())?;
        local::save(SaveAs {
            take: true,
            ..to.file(mine)
        })
        .await?;
        Ok(to.target)
    }

    #[component]
    pub fn WhereSaved(target: String) -> Element {
        let state = use_saved(target);
        rsx! {
            if let Some(state) = state() {
                SaveStatus { state }
            }
        }
    }
}

/// In a browser or on a phone: files come and go through the node.
#[cfg(not(all(feature = "local", not(target_arch = "wasm32"))))]
mod here {
    use drive_dioxus::files::{NodeFiles, SaveState, SaveStatus};

    use super::*;

    pub fn use_this_device() -> Option<String> {
        None
    }

    #[component]
    pub fn File(target: String, name: String) -> Element {
        rsx! {
            div { class: "file", title: "{target}", "{name}" }
        }
    }

    pub async fn save(node: NodeFiles, to: SaveTo, words: String) -> Result<String, String> {
        Ok(node.save(&to, words.into_bytes()).await?.target)
    }

    #[component]
    pub fn WhereSaved(target: String) -> Element {
        rsx! {
            span { title: "{target}",
                SaveStatus { state: SaveState::OnDrive { computers: 0 } }
            }
        }
    }
}

const CSS: &str = "
*{box-sizing:border-box}
html,body,#main{height:100%;margin:0}
body{background:#0b0b0d;color:#f4f4f5;font:16px/1.5 -apple-system,system-ui,sans-serif}
main{display:grid;grid-template-columns:minmax(0,1fr);height:100%}
main.first{place-items:center}
button,input,textarea{font:inherit;color:inherit}
button{min-height:44px;padding:0 16px;border:0;border-radius:12px;background:#1f1f23;font-weight:600;cursor:pointer}
button.main{background:#2dd4bf;color:#042f2a}
nav{display:flex;flex-direction:column;gap:4px;padding:16px;overflow:auto}
nav button{flex:none;text-align:left;background:none;font-weight:500;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
nav button.main{background:#2dd4bf;margin-bottom:8px;text-align:center;font-weight:600}
nav button.on{background:#1f1f23}
article{display:none;min-width:0;padding:16px;gap:16px;overflow:auto;grid-template-columns:minmax(0,1fr);grid-template-rows:auto minmax(220px,1fr) auto}
main.chosen nav{display:none}
main.chosen article{display:grid}
header{display:flex;align-items:center;gap:12px;min-width:0}
header input{flex:1;min-width:0;border:0;outline:0;background:none;font-size:22px;font-weight:700}
.back{padding:0 14px;font-size:24px;line-height:1}
textarea{border:0;outline:0;resize:none;background:none;min-width:0;font-size:17px}
aside{display:flex;flex-direction:column;gap:14px;min-width:0}
.acts{display:flex;flex-wrap:wrap;gap:8px}
.acts button{flex:1 1 150px}
.file{min-height:44px;display:flex;align-items:center;min-width:0;padding:8px 14px;border-radius:12px;background:#141417}
.file>*{flex:1;min-width:0;overflow:hidden;text-overflow:ellipsis}
.why{margin:0;color:#fca5a5}
@media (min-width:760px){
main:not(.first),main.chosen{grid-template-columns:240px minmax(0,1fr)}
main nav,main.chosen nav{display:flex}
main article,main.chosen article{display:grid;padding:20px 24px}
.back{display:none}
}
@media (min-width:1100px){
main:not(.first),main.chosen{grid-template-columns:280px minmax(0,1fr)}
main article,main.chosen article{grid-template-columns:minmax(0,1fr) 340px;grid-template-rows:auto minmax(0,1fr)}
header{grid-column:1/-1}
aside{overflow:auto}
}
";
