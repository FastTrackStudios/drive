//! What every page has in common: what it shows while it waits, when it
//! has nothing to list and when the node didn't answer; how numbers read;
//! the message with an Undo.

use app_shell::ui::{Shell, ToastSpec};
use dioxus::prelude::*;
use serde::de::DeserializeOwned;

pub const STYLE: Asset = asset!("/assets/common.css");

/// The node's answer to a GET, read as `T`: `None` when it could not be
/// reached, refused, or said something else. Draw the three cases apart:
/// [`Waiting`] while the resource has no value, [`Failed`] on `None`.
pub async fn ask<T: DeserializeOwned>(url: String) -> Option<T> {
    let (status, bytes) = crate::host::request("GET", &url, None, None).await?;
    if !(200..300).contains(&status) {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

/// Rows on their way. They fade in after a moment, so a page that is there
/// at once never shows them.
#[component]
pub fn Waiting(#[props(default = 5)] rows: usize) -> Element {
    rsx! {
        div { class: "waitrows", role: "status", "aria-label": "Loading",
            for i in 0..rows {
                i { key: "{i}" }
            }
        }
    }
}

/// A page (or a part of one) with nothing in it: a picture, a few words,
/// and at most one thing to do about it (`children`).
#[component]
pub fn Nothing(
    /// An icon of the set (`Folder`, `Tags`, …).
    #[props(into)]
    icon: Option<String>,
    #[props(into)] words: String,
    children: Element,
) -> Element {
    rsx! {
        div { class: "nothing",
            if let Some(ic) = icon {
                img { src: crate::browser::icon(&ic), alt: "", draggable: false }
            }
            p { "{words}" }
            {children}
        }
    }
}

/// What the node didn't answer, with a way to ask it again.
#[component]
pub fn Failed(#[props(into)] words: String, on_again: EventHandler<()>) -> Element {
    rsx! {
        div { class: "nothing", role: "alert",
            p { "{words}" }
            button { class: "primary ghost", onclick: move |_| on_again.call(()), "Try again" }
        }
    }
}

/// `words` in a passing message with an Undo on it.
///
/// The message outlives the row or the page that showed it (what it was
/// about is gone from there at once), so its Undo is the window's: a
/// callback goes with the component it is made in, and calling one that is
/// gone stops the app.
pub fn undoable(shell: Shell, words: impl Into<String>, undo: impl FnMut(()) + 'static) {
    let toast = dioxus::core::Runtime::current()
        .in_scope(ScopeId::ROOT, || ToastSpec::new(words).action("Undo", undo));
    shell.show_toast(toast.duration(std::time::Duration::from_secs(8)));
}

/// `12,527`.
pub fn number(n: impl TryInto<u64>) -> String {
    let digits = n.try_into().unwrap_or(0).to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `1 file`, `12,527 files`: for words that take an s.
pub fn counted(n: usize, one: &str) -> String {
    let s = if n == 1 { "" } else { "s" };
    format!("{} {one}{s}", number(n))
}

/// A size in three figures: `986 B`, `4.2 KB`, `187 MB`, `1.02 TB`.
pub fn human(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let (mut size, mut unit) = (n as f64, 0);
    while size >= 1000.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    let places = match unit {
        0 => 0,
        4 => 2,
        _ if size < 99.95 => 1,
        _ => 0,
    };
    format!("{size:.places$} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_read_at_a_glance() {
        assert_eq!(number(0u64), "0");
        assert_eq!(number(999usize), "999");
        assert_eq!(number(12_527u64), "12,527");
        assert_eq!(number(1_000_000i64), "1,000,000");
        assert_eq!(counted(1, "file"), "1 file");
        assert_eq!(counted(1200, "file"), "1,200 files");
    }

    #[test]
    fn sizes_keep_three_figures() {
        let gb = 1u64 << 30;
        assert_eq!(human(0), "0 B");
        assert_eq!(human(999), "999 B");
        assert_eq!(human(1003 * 1024), "1.0 MB");
        assert_eq!(human(187 << 20), "187 MB");
        assert_eq!(human(42 * gb / 10), "4.2 GB");
        assert_eq!(human(1008 * gb), "0.98 TB");
        assert_eq!(human(3 * 1024 * gb), "3.00 TB");
    }
}
