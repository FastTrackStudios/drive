//! What the day's pages (the Inbox, the Calendar, Notes) and the raw
//! documents have in common: their look, and what they show before there is
//! anything to list.

use app_shell::ui::{Icon, Shell, under};
use dioxus::prelude::*;
use drive_dioxus::{Status, use_drive};

use crate::common::{Nothing, Waiting};

pub const STYLE: Asset = asset!("/assets/day.css");

/// Taking something away.
pub const TRASH: Icon = Icon(&[
    "M3 6h18",
    "M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6",
    "M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2",
]);

/// In place of an empty list: `words` once the answer is in (`answered`);
/// until then rows on their way, or that there is no connection.
#[component]
pub fn NothingIn(icon: String, words: String, answered: bool, children: Element) -> Element {
    let status = use_drive().status;
    // Each new try says "connecting" for a moment: still offline.
    let mut lost = use_signal(|| false);
    use_effect(move || match status() {
        Status::Offline => lost.set(true),
        Status::Online => lost.set(false),
        Status::Connecting => {}
    });
    if answered {
        rsx! {
            Nothing { icon, words, {children} }
        }
    } else if lost() {
        rsx! {
            Nothing { icon, words: "Offline" }
        }
    } else {
        rsx! {
            Waiting {}
        }
    }
}

/// Enter, and not the one that ends a word in an input method.
pub fn entered(e: &KeyboardEvent) -> bool {
    e.key() == Key::Named(NamedKey::Enter) && !e.is_composing()
}

/// Where the menu of the button just pressed opens: under it, or as far up
/// as its `rows` need to be inside the window.
pub fn menu_at(shell: Shell, e: &MouseEvent, rows: usize) -> (f64, f64) {
    let (x, y) = under(e, 40.0);
    let (_, height) = shell.viewport();
    (x, fitting(y, height, rows))
}

/// `y`, or less when a menu of `rows` would leave a window `height` high
/// (0: not known).
fn fitting(y: f64, height: f64, rows: usize) -> f64 {
    let needs = rows as f64 * 32.0 + 16.0;
    if height > 0.0 {
        y.min((height - needs).max(0.0))
    } else {
        y
    }
}

/// `title` as much as a passing message has room for.
pub fn short(title: &str) -> String {
    const ROOM: usize = 32;
    let title = title.trim();
    if title.chars().count() <= ROOM {
        return title.to_string();
    }
    let cut: String = title.chars().take(ROOM - 1).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_title_is_cut_for_a_message() {
        assert_eq!(short(" Order strings "), "Order strings");
        let long = short("Ask the hall about the piano, the lights and the parking");
        assert_eq!(long, "Ask the hall about the piano, t…");
        assert_eq!(short(&"é".repeat(40)).chars().count(), 32);
    }

    #[test]
    fn a_menu_near_the_bottom_opens_higher() {
        assert_eq!(fitting(100.0, 800.0, 4), 100.0);
        assert_eq!(fitting(780.0, 800.0, 4), 656.0);
        assert_eq!(fitting(780.0, 0.0, 4), 780.0);
        assert_eq!(fitting(50.0, 60.0, 4), 0.0);
    }
}
