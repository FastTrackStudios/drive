//! "Open from Drive".

use dioxus::prelude::*;

use super::Picked;
use super::look::{Handle, focus, use_look};
use super::model::Row;
use super::row::Rows;
use super::sheet::{Act, Sheet};

/// Pick a file of the Drive, or several.
///
/// ```ignore
/// OpenDialog { kinds: vec!["audio".into()], on_pick: move |files| { .. }, on_close: move |()| { .. } }
/// ```
///
/// The app takes the dialog off the page, both when files are picked and
/// when it is closed.
#[component]
pub fn OpenDialog(
    /// Extensions (`wav`) or Drive kinds (`audio`). Empty: every file.
    #[props(default)]
    kinds: Vec<String>,
    /// "Open from Drive" unless it says something else.
    #[props(into, default)]
    title: String,
    /// The folder to start in, as a path. Empty: where the last dialog was.
    #[props(default)]
    start: String,
    /// This computer's device id, when a Drive runs on it.
    #[props(default)]
    this_device: Option<String>,
    /// More than one file can be picked.
    #[props(default)]
    many: bool,
    on_pick: EventHandler<Vec<Picked>>,
    on_close: EventHandler<()>,
) -> Element {
    let look = use_look(kinds, &start, this_device, many);
    let last: Handle = use_signal(|| None);
    use_effect(move || {
        if look.list.read().is_some() {
            focus(look.list);
        }
    });

    let act = use_callback(move |_: ()| {
        let chosen = look.chosen_rows();
        if let [one] = chosen.as_slice()
            && one.dir
        {
            look.go(Some(one.id));
            return;
        }
        let files: Vec<Picked> = chosen
            .iter()
            .filter(|r| !r.dir && look.can_open(r))
            .map(|r| look.picked(r))
            .collect();
        if !files.is_empty() {
            on_pick.call(files);
        }
    });

    let chosen = look.chosen_rows();
    let ready = chosen.iter().any(|r| look.can_open(r));
    let count = chosen.len();
    let title = if title.is_empty() {
        "Open from Drive".to_string()
    } else {
        title
    };

    rsx! {
        Sheet {
            look,
            title,
            last,
            taps_open: !many,
            on_enter: act,
            on_close,
            Rows {
                look,
                taps_open: !many,
                on_choose: move |_: Row| {},
                on_open: move |row: Row| on_pick.call(vec![look.picked(&row)]),
                on_enter: act,
            }
            div { class: "dfd-foot",
                div { class: "dfd-count",
                    if count > 1 { "{count} selected" }
                }
                button { class: "dfd-cancel", onclick: move |_| on_close.call(()), "Cancel" }
                Act { label: "Open", ready, last, on_act: act }
            }
        }
    }
}
