//! The list of a dialog: one row for each folder and file. Only the rows
//! around those on the screen are drawn, however many there are.

use std::collections::HashMap;
use std::sync::LazyLock;

use dioxus::prelude::*;

use super::look::Look;
use super::model::{self, DRAWN, Row, Seen};

macro_rules! icons {
    ($($name:literal)*) => {
        [$((
            $name,
            include_bytes!(concat!("../../../../apps/drive/assets/icons/", $name, ".webp")).as_slice(),
        )),*]
    };
}

/// The Drive app's own icons (its assets/icons, with their NOTICE), carried
/// in the code so a dialog looks the same in any app.
static ICONS: LazyLock<HashMap<&'static str, String>> = LazyLock::new(|| {
    icons!(
        "Archive" "Audio" "Book" "Collection" "Database" "Document" "Document_pdf" "Document_xls"
        "Executable" "Folder" "Image" "Package" "Scrapbook" "Text_txt" "TextAlt" "Undefined"
        "Video" "Widget"
    )
    .into_iter()
    .map(|(name, bytes)| (name, model::data_uri("image/webp", bytes)))
    .collect()
});

/// An icon's address, by its name in the kinds.
pub fn icon(name: &str) -> &'static str {
    ICONS
        .get(name)
        .or_else(|| ICONS.get("Undefined"))
        .map_or("", String::as_str)
}

/// "Dec 3, 2026", as the Drive app writes it. Nothing for a time not known.
fn date(ms: i64) -> String {
    const M: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    if ms <= 0 {
        return String::new();
    }
    let (month, day, year) = crate::env::date_parts(ms as f64);
    format!("{} {day}, {year}", M[month as usize % 12])
}

/// The rows of `look`. `on_choose`: a row was chosen with one press;
/// `on_open`: a file was opened (a double click, or a tap when
/// `taps_open`); `on_enter`: Enter on what is chosen.
#[component]
pub fn Rows(
    look: Look,
    #[props(default)] taps_open: bool,
    on_choose: EventHandler<Row>,
    on_open: EventHandler<Row>,
    on_enter: EventHandler<()>,
) -> Element {
    let seen = use_memo(move || look.seen());
    // A window made wider or a phone turned round has rows of another
    // height, and nothing says so: look again now and then.
    use_future(move || async move {
        loop {
            drive_client::sleep(700).await;
            if look.rows.peek().len() > DRAWN {
                look.follow_scroll().await;
            }
        }
    });

    let open = move |row: Row| {
        if row.dir {
            look.go(Some(row.id));
        } else if look.can_open(&row) {
            on_open.call(row);
        }
    };
    let press = use_callback(move |(row, index, keys): (Row, usize, Modifiers)| {
        if look.just_moved() {
            return;
        }
        let touch = *look.touch.peek();
        if touch && (row.dir || taps_open) {
            open(row);
        } else if look.many && (touch || keys.ctrl() || keys.meta()) {
            look.toggle(&row);
        } else if look.many && keys.shift() {
            look.choose_to(index);
        } else {
            look.choose(&row);
            if look.can_open(&row) {
                on_choose.call(row);
            }
        }
    });
    let double = use_callback(move |row: Row| {
        // Two taps are two taps: each has done what it does.
        if !*look.touch.peek() && !look.just_moved() {
            open(row);
        }
    });

    let count = look.rows.read().len();
    let (from, drawn) = seen();
    let after = count.saturating_sub(from + drawn.len());
    let searching = (look.searching)();
    let at = (look.at)();
    let chosen = look.chosen.read();
    let active = drawn
        .iter()
        .find(|s| Some(s.row.id) == at)
        .map(|s| format!("dfd-{}", s.row.id));

    rsx! {
        div {
            class: "dfd-list",
            role: "listbox",
            tabindex: "0",
            "aria-label": "Files",
            "aria-multiselectable": look.many.then_some("true"),
            "aria-activedescendant": active,
            onmounted: move |e: MountedEvent| {
                let mut list = look.list;
                list.set(Some(e.data()));
            },
            onscroll: move |_| {
                spawn(look.follow_scroll());
            },
            onpointerdown: move |e: PointerEvent| {
                let mut touch = look.touch;
                touch.set(matches!(e.pointer_type().as_str(), "touch" | "pen"));
            },
            onkeydown: move |e: KeyboardEvent| {
                if e.key() == Key::Named(NamedKey::Enter) {
                    e.stop_propagation();
                    e.prevent_default();
                    on_enter.call(());
                }
            },
            // Always here, to know how tall a row is on this screen.
            div {
                class: "dfd-ruler",
                "aria-hidden": "true",
                onmounted: move |e: MountedEvent| {
                    let mut ruler = look.ruler;
                    ruler.set(Some(e.data()));
                },
            }
            if (look.loading)() {
                for width in [46, 62, 38] {
                    div { key: "{width}", class: "dfd-row", "aria-hidden": "true",
                        div { class: "dfd-bone" }
                        div { class: "dfd-bone", style: "width:{width}%;" }
                    }
                }
            } else if count == 0 {
                div { class: "dfd-none",
                    if searching { "No match" } else { "Nothing here" }
                }
            } else {
                div { style: "height:calc(var(--dfd-row) * {from});" }
                for (i, seen) in drawn.iter().enumerate() {
                    RowView {
                        key: "{seen.row.id}",
                        seen: seen.clone(),
                        index: from + i,
                        count,
                        on: chosen.contains(&seen.row.id),
                        at: at == Some(seen.row.id),
                        found: searching,
                        on_press: press,
                        on_double: double,
                    }
                }
                div { style: "height:calc(var(--dfd-row) * {after});" }
            }
        }
    }
}

/// One row: icon, name, where it is, and when it changed.
#[component]
fn RowView(
    seen: Seen,
    index: usize,
    count: usize,
    /// It is chosen.
    on: bool,
    /// The keyboard is on it.
    at: bool,
    /// A search found it, so it says which folder it is in.
    found: bool,
    on_press: EventHandler<(Row, usize, Modifiers)>,
    on_double: EventHandler<Row>,
) -> Element {
    let Seen { row, caption, away } = seen;
    let (head, tail) = model::halves(&row.name);
    let folder = if found {
        model::folder_of(&row.path)
    } else {
        ""
    };
    let mut class = String::from("dfd-row");
    for (is, name) in [
        (index % 2 == 1, " alt"),
        (on, " on"),
        (at, " at"),
        (away, " away"),
        (caption.is_empty(), " bare"),
    ] {
        if is {
            class.push_str(name);
        }
    }
    let place = index + 1;
    let when = date(row.mtime);
    let picture = icon(&row.icon);
    let (pressed, doubled) = (row.clone(), row.clone());
    rsx! {
        div {
            id: "dfd-{row.id}",
            class: "{class}",
            role: "option",
            title: "{row.name}",
            "aria-selected": "{on}",
            "aria-disabled": away.then_some("true"),
            "aria-setsize": "{count}",
            "aria-posinset": "{place}",
            onclick: move |e: MouseEvent| on_press.call((pressed.clone(), index, e.modifiers())),
            ondoubleclick: move |_| on_double.call(doubled.clone()),
            img { class: "dfd-icon", src: "{picture}", alt: "" }
            span { class: "dfd-name",
                span { class: "dfd-start", "{head}" }
                if !tail.is_empty() {
                    span { class: "dfd-end", "{tail}" }
                }
                if !folder.is_empty() {
                    span { class: "dfd-in", "{folder}" }
                }
            }
            span { class: "dfd-where", "{caption}" }
            span { class: "dfd-when", "{when}" }
        }
    }
}
