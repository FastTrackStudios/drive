//! What the pages that are no list of files are made of (Overview,
//! Protection, Devices, All orgs, Sites): one left edge, one size of title,
//! tiles of one height, and the node's answers, asked again by themselves
//! once it is back.

use dioxus::prelude::*;
use drive_dioxus::{Doc, DocState, Status, use_drive};
use serde::de::DeserializeOwned;

use crate::browser::icon;
use crate::common::{Nothing, Waiting, ask};

pub const STYLE: Asset = asset!("/assets/pages.css");

/// Said when the node does not answer.
pub const UNREACHABLE: &str = "Drive can't be reached";

/// What the node said: `None` while it is asked, `Some(None)` when it did
/// not answer.
pub type Answer<T> = Option<Option<T>>;

/// The node's answer to `url`, and a way to ask it again. It is asked again
/// by itself when `rev` moves (the last answer stays until the next is
/// there), and after a failure once this app is connected again. The answer
/// to another `url` is never given for this one's.
pub fn use_answer<T: DeserializeOwned + Clone + 'static>(
    url: String,
    rev: u64,
) -> (Answer<T>, Callback<()>) {
    let status = use_drive().status;
    let wanted = url.clone();
    let mut asked = use_resource(use_reactive!(|(url, rev)| async move {
        let _ = rev;
        let said = ask::<T>(url.clone()).await;
        (url, said)
    }));
    let again = use_callback(move |()| {
        asked.clear();
        asked.restart();
    });
    use_effect(move || {
        let back = status() == Status::Online;
        if back && matches!(&*asked.peek(), Some((_, None))) {
            again.call(());
        }
    });
    let said = match &*asked.read() {
        Some((of, said)) if *of == wanted => Some(said.clone()),
        _ => None,
    };
    (said, again)
}

/// A number that moves when `doc` does, and once more when the node has
/// what was changed here: asked before that, it answers without it.
pub fn node_rev(doc: &Doc) -> u64 {
    doc.rev() * 2 + u64::from(doc.state() == DocState::Saved)
}

/// In place of what a document has not said yet: rows on their way, or that
/// Drive can't be reached (this app keeps trying by itself).
#[component]
pub fn NotYet(doc: Doc, #[props(default = 4)] rows: usize) -> Element {
    let status = use_drive().status;
    let mut lost = use_signal(|| false);
    use_effect(move || match status() {
        Status::Offline => lost.set(true),
        Status::Online => lost.set(false),
        // Trying again: what is said stays until that has gone well.
        Status::Connecting => {}
    });
    rsx! {
        if lost() && doc.restored() {
            Nothing { words: UNREACHABLE }
        } else {
            Waiting { rows }
        }
    }
}

/// Whether this app is connected: while it is not, it cannot say who is.
pub fn use_connected() -> bool {
    (use_drive().status)() == Status::Online
}

/// A page's head: its title, a few words on how much is in it, and at the
/// right what can be done. A phone's top bar already says the title, so
/// there only one that says more is kept (`keep`).
#[component]
pub fn Head(
    #[props(into)] title: String,
    #[props(into, default)] note: String,
    #[props(default)] keep: bool,
    children: Element,
) -> Element {
    rsx! {
        div { class: if keep { "pghead keep" } else { "pghead" },
            h1 { "{title}" }
            if !note.is_empty() {
                span { class: "pgnote", "{note}" }
            }
            {children}
        }
    }
}

/// One tile of a row of them, all one height: a picture, what it says and a
/// line under it. A press always leads somewhere.
#[component]
pub fn Tile(
    /// An icon of the set (`Lock`, `Laptop`, …).
    #[props(into)]
    picture: String,
    #[props(into)] says: String,
    #[props(into)] under: String,
    /// `good` or `warn` when what it says is to be noticed.
    #[props(default)]
    tone: &'static str,
    /// Still asked for: a grey bar in place of what it says.
    #[props(default)]
    waiting: bool,
    /// A kind's color, as in the bar above it.
    hue: Option<u32>,
    onpress: EventHandler<()>,
) -> Element {
    rsx! {
        button { class: "pgtile", onclick: move |_| onpress.call(()),
            img { src: icon(&picture), alt: "", draggable: false }
            span { class: "pgsays",
                if waiting {
                    i { class: "pgwait", role: "status", "aria-label": "Loading" }
                } else {
                    b { class: "{tone}", title: "{says}", "{says}" }
                }
                span { class: "pgunder", title: "{under}",
                    if let Some(h) = hue {
                        i { class: "pgswatch", style: "background: oklch(.68 .14 {h})" }
                    }
                    "{under}"
                }
            }
        }
    }
}

/// How full or how done something is, of 100. `label` says it in words, for
/// whoever does not see the bar.
#[component]
pub fn Meter(
    percent: u64,
    #[props(into)] label: String,
    #[props(default)] tone: &'static str,
) -> Element {
    let percent = percent.min(100);
    rsx! {
        div {
            class: "pgmeter {tone}",
            role: "img",
            "aria-label": "{label}",
            div { style: "width: {percent}%" }
        }
    }
}

/// `part` of `whole` in percent, rounded down so that only all of it is 100
/// (and none of nothing is short).
pub fn percent(part: u64, whole: u64) -> u64 {
    (part.min(whole) * 100).checked_div(whole).unwrap_or(100)
}

/// `word` as one word of a shell command, whatever is in it: names come
/// from everyone in the org, and what is copied here is run.
pub fn quoted(word: &str) -> String {
    let word: String = word.chars().filter(|c| !c.is_control()).collect();
    let plain = |c: char| c.is_ascii_alphanumeric() || "-_./:@".contains(c);
    if !word.is_empty() && !word.starts_with('-') && word.chars().all(plain) {
        return word;
    }
    format!("'{}'", word.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_all_of_it_is_a_hundred_percent() {
        assert_eq!(percent(0, 12_527), 0);
        assert_eq!(percent(12_526, 12_527), 99);
        assert_eq!(percent(12_527, 12_527), 100);
        assert_eq!(percent(0, 0), 100);
        assert_eq!(percent(9, 3), 100);
    }

    #[test]
    fn a_name_in_a_command_stays_one_word() {
        assert_eq!(quoted("Music"), "Music");
        assert_eq!(quoted("Studio PC"), "'Studio PC'");
        assert_eq!(quoted("Mia's Laptop"), r"'Mia'\''s Laptop'");
        assert_eq!(quoted("$(reboot); x"), "'$(reboot); x'");
        assert_eq!(quoted("a\nreboot"), "areboot");
        assert_eq!(quoted("--all"), "'--all'");
        assert_eq!(quoted(""), "''");
    }
}
