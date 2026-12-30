//! A phone's page: the bar over it (one round button, where that leads, the
//! page's few tools in a capsule) and its name in big letters, the first
//! thing on it. Once that has scrolled away the bar says it.

use app_shell::ui::{DragArea, Icon, IconView, WindowLights, icons, use_shell};
use dioxus::prelude::*;
use drive_dioxus::use_drive;

use crate::browser::Place;
use crate::nav::{At, use_nav};
use crate::shell::{path_menu, use_crumbs};

/// Loaded after every other style sheet: it lays the same pages out anew.
pub const STYLE: Asset = asset!("/assets/phone.css");

/// Back, wherever there is one: Session's, and the phone's own.
pub const BACK: Icon = Icon(&["m15 18-6-6 6-6"]);

/// Scrolled this far, the page's name is under the bar.
const NAMED: f64 = 44.0;

/// What an org is called: its id, written like a name.
pub fn org_label(id: &str) -> String {
    let id = if id.is_empty() { "drive" } else { id };
    let mut letters = id.chars();
    letters
        .next()
        .map(|first| first.to_uppercase().chain(letters).collect())
        .unwrap_or_default()
}

/// What a place is called on its own page.
fn name_of(space: &str, place: &Place, crumbs: &[(String, Option<Place>)]) -> String {
    match place {
        Place::Drive(None) => org_label(space),
        _ => crumbs.last().map(|c| c.0.clone()).unwrap_or_default(),
    }
}

/// Where the pill leads: nothing is behind these, the menu is.
fn is_top(place: &Place) -> bool {
    matches!(
        place,
        Place::Drive(None) | Place::Overview | Place::Tags | Place::Projects
    )
}

/// Whether the page's first thing is its name, drawn here: a project's and
/// a note's can be changed in place, and Search begins with its field.
fn has_title(place: &Place) -> bool {
    !matches!(place, Place::Overview | Place::Project(_) | Place::Note(_))
}

/// A plain symbol to press.
#[component]
pub fn Tool(
    icon: Icon,
    #[props(into)] label: String,
    onpress: EventHandler<MouseEvent>,
) -> Element {
    rsx! {
        button {
            class: "ptool",
            title: "{label}",
            "aria-label": "{label}",
            onclick: move |e| onpress.call(e),
            IconView { icon, size: 20.0 }
        }
    }
}

/// The bar. `tools` are the page's own, `search` is the field in its place
/// (Search), `under` a line under it.
#[component]
pub fn Bar(
    space: String,
    tools: Element,
    search: Option<Element>,
    under: Option<Element>,
) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let place = (nav.place)();
    let behind = nav.behind().filter(|_| !is_top(&place));
    let many = shell.tabs_shown();
    let count = shell.layout.read().tab_count();
    rsx! {
        div { class: "as-topbar pbar", "data-form": "phone",
            div { class: "pbarrow",
                WindowLights {}
                if let Some(search) = search {
                    {search}
                } else {
                    if behind.is_some() {
                        button { class: "pround", "aria-label": "Back", onclick: move |_| nav.back_or_up(),
                            IconView { icon: BACK, size: 22.0 }
                        }
                    } else {
                        button { class: "pround", "aria-label": "Menu", onclick: move |_| shell.set_drawer(true),
                            IconView { icon: icons::MENU, size: 20.0 }
                        }
                    }
                    DragArea { style: "flex: 1 1 0px; min-width: 0;".to_owned(),
                        Lead { key: "{nav.pane.peek()} {space}", space, behind }
                    }
                }
                div { class: "ptools",
                    {tools}
                    if many {
                        button { class: "ptool", "aria-label": "All tabs", onclick: move |_| shell.show_switcher(true),
                            span { class: "ptabs", "{count}" }
                        }
                    }
                }
            }
            {under}
        }
    }
}

/// Beside the round button: the name of where it leads; once the page's own
/// name is out of sight, that, with the folders above behind it.
#[component]
fn Lead(space: String, behind: Option<At>) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let org = use_drive().org.clone();
    let place = (nav.place)();
    let crumbs = use_crumbs(&space, &place);
    let scrolled = use_memo(move || nav.page.scrolled() > NAMED);
    if scrolled() && place != Place::Overview {
        let name = name_of(&space, &place, &crumbs);
        return rsx! {
            button {
                class: "pnow",
                "aria-haspopup": "menu",
                onclick: move |e| path_menu(shell, nav, &crumbs, &e),
                "{name}"
            }
        };
    }
    let Some(At { place, within }) = behind else {
        return rsx! {};
    };
    let space = within.unwrap_or(org);
    rsx! {
        // The round button says it already.
        button { class: "pwas", "aria-hidden": "true", tabindex: "-1", onclick: move |_| nav.back_or_up(),
            NameOf { key: "{space}", space, place }
        }
    }
}

#[component]
fn NameOf(space: String, place: Place) -> Element {
    let crumbs = use_crumbs(&space, &place);
    let name = name_of(&space, &place, &crumbs);
    rsx! { "{name}" }
}

/// The page's name, over all it holds. A press opens the folders above it.
#[component]
pub fn Title(space: String) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let place = (nav.place)();
    let crumbs = use_crumbs(&space, &place);
    if !has_title(&place) || !nav.query.read().is_empty() {
        return rsx! {};
    }
    let name = name_of(&space, &place, &crumbs);
    rsx! {
        h1 { class: "bigname", onclick: move |e| path_menu(shell, nav, &crumbs, &e), "{name}" }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_orgs_name_begins_with_a_capital() {
        assert_eq!(org_label("home"), "Home");
        assert_eq!(org_label("élan-films"), "Élan-films");
        assert_eq!(org_label(""), "Drive");
    }

    #[test]
    fn the_first_page_is_called_after_the_org() {
        let crumbs = [("Drive".to_string(), Some(Place::Drive(None)))];
        assert_eq!(name_of("home", &Place::Drive(None), &crumbs), "Home");
        let crumbs = [("Tags".to_string(), None)];
        assert_eq!(name_of("home", &Place::Tags, &crumbs), "Tags");
        assert_eq!(name_of("home", &Place::Tags, &[]), "");
    }

    #[test]
    fn the_pills_places_have_the_menu_and_the_rest_a_way_back() {
        assert!(is_top(&Place::Tags) && is_top(&Place::Drive(None)));
        assert!(!is_top(&Place::Tag("t".into())) && !is_top(&Place::Inbox));
    }
}
