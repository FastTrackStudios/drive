//! One computer (or one storage) on its own: whether it is on, its folders
//! in Drive and its disks, each a press away.

use dioxus::prelude::*;
use drive_dioxus::use_doc;
use drive_files::{space, space_doc};

use crate::browse::{root_icon, use_roots};
use crate::browser::{device_icon, icon, online, s};
use crate::common::{Nothing, Waiting, counted, human};
use crate::nav::{Place, use_nav};
use crate::shell::storage_icon;

#[component]
pub fn ComputerPage(space: String, id: String) -> Element {
    let reg = use_doc(space_doc(&space));
    let registry = reg.loro();
    let device = space::devices(&registry).into_iter().find(|d| d.id == id);
    let storage = space::storages(&registry).into_iter().find(|s| s.id == id);
    let (name, picture, runs_on) = match (&device, &storage) {
        (Some(d), _) => (d.name.clone(), device_icon(d), d.id.clone()),
        (None, Some(st)) => (st.name.clone(), storage_icon(&st.scheme), st.device.clone()),
        (None, None) if reg.synced() => {
            return rsx! {
                Nothing { icon: "PC", words: "This computer is no longer in Drive." }
            };
        }
        (None, None) => {
            return rsx! {
                div { class: "pane", Waiting {} }
            };
        }
    };
    let on = online(&reg).contains(&runs_on);
    let folders: Vec<space::Location> = space::locations(&registry)
        .into_iter()
        .filter(|l| {
            if storage.is_some() {
                l.storage == id
            } else {
                l.device == id && l.storage.is_empty()
            }
        })
        .collect();
    let bare = folders.is_empty();
    rsx! {
        section { class: "pane",
            div { class: "machinehead",
                img { src: icon(picture), alt: "" }
                div { class: "pmain",
                    h1 { "{name}" }
                    span { class: if on { "count on" } else { "count" },
                        span { class: if on { "dot on" } else { "dot" } }
                        if on { "On" } else { "Off" }
                    }
                }
            }
            if !bare {
                h2 { class: "sec", "Folders" }
                div { class: "placerows",
                    for l in folders {
                        FolderRow { key: "{l.id}", l }
                    }
                }
            }
            if storage.is_none() {
                Disks { key: "{id}", space: space.clone(), device: id.clone(), bare }
            } else if bare {
                Nothing { icon: "Folder", words: "No folders here yet." }
            }
        }
    }
}

/// One of its folders that Drive knows.
#[component]
fn FolderRow(l: space::Location) -> Element {
    let nav = use_nav();
    let to = Place::Location {
        loc: l.id.clone(),
        path: String::new(),
    };
    let picture = if l.mirror_of.is_empty() {
        "Folder"
    } else {
        "LocationReplica"
    };
    let bytes = u64::try_from(l.bytes).unwrap_or(0);
    let files = usize::try_from(l.files).unwrap_or(0);
    let holds = format!("{} · {}", counted(files, "file"), human(bytes));
    rsx! {
        button { class: "placerow", onclick: move |_| nav.go(to.clone()),
            img { src: icon(picture), alt: "" }
            span { class: "pmain",
                b { "{l.name}" }
                span { class: "s1", "{l.path}" }
            }
            if files > 0 {
                span { class: "count", "{holds}" }
            }
        }
    }
}

/// Its disks as it says they are now, or was last known to have.
#[component]
fn Disks(
    space: String,
    device: String,
    /// Nothing is over them on the page.
    bare: bool,
) -> Element {
    let nav = use_nav();
    let roots = use_roots(space.clone(), device.clone());
    let list = match roots() {
        None => return rsx! { Waiting { rows: 2 } },
        Some(answer) => answer.map(|(_, list, _)| list).unwrap_or_default(),
    };
    if list.is_empty() {
        return if bare {
            rsx! { Nothing { icon: "PC", words: "Nothing from this computer yet." } }
        } else {
            rsx! {}
        };
    }
    rsx! {
        h2 { class: "sec", "Disks" }
        div { class: "placerows",
            for r in list {
                {
                    let (mount, name) = (s(&r, "mount"), s(&r, "name"));
                    let total = r["total"].as_u64().unwrap_or(0);
                    let free = r["free"].as_u64().unwrap_or(0).min(total);
                    let to = Place::Volume { device: device.clone(), root: mount.clone(), path: String::new() };
                    let used = if total > 0 { (total - free) as f64 * 100.0 / total as f64 } else { 0.0 };
                    rsx! {
                        button {
                            key: "{mount}",
                            class: "placerow",
                            onclick: move |_| nav.go(to.clone()),
                            img { src: icon(root_icon(&r)), alt: "" }
                            span { class: "pmain",
                                b { "{name}" }
                                if total > 0 {
                                    span { class: "meter small",
                                        i { class: if used > 90.0 { "fill full" } else { "fill" }, style: "width: {used:.1}%" }
                                    }
                                }
                            }
                            if total > 0 {
                                span { class: "count", "{human(free)} free of {human(total)}" }
                            }
                        }
                    }
                }
            }
        }
    }
}
