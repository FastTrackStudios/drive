//! All orgs: every org you are in at a glance (its computers, its
//! projects, what its apps keep), and everything the apps keep across all
//! of them. Opening an org switches every app on this address to it.

use dioxus::prelude::*;
use drive_dioxus::{use_doc, use_docs_everywhere, use_drive};
use drive_files::{projects, space};

use serde::Deserialize;

use crate::browser::{Place, app_label, icon, online, project_icon, use_nav};
use crate::common::{Failed, Nothing, Waiting, counted, human};
use crate::page::{Head, UNREACHABLE, use_answer, use_connected};
use crate::phone::org_label;

/// One org's share of an app's documents: (org, how many, their bytes).
type OrgDocs = (String, usize, u64);

/// `/orgs`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Orgs {
    orgs: Vec<String>,
}

/// How many projects an org's card names before it says how many more.
const NAMED: usize = 6;

#[component]
pub fn AllOrgs(here: String) -> Element {
    let (orgs, again) = use_answer::<Orgs>("/orgs".to_string(), 0);
    let docs = use_docs_everywhere("");
    let Some(answer) = orgs else {
        return rsx! {
            div { class: "pg",
                Head { title: "All orgs" }
                Waiting { rows: 3 }
            }
        };
    };
    let Some(Orgs { orgs: list }) = answer else {
        return rsx! {
            div { class: "pg",
                Head { title: "All orgs" }
                Failed { words: UNREACHABLE, on_again: again }
            }
        };
    };
    // Every app's documents, by app, then by org.
    let mut apps: Vec<(String, Vec<OrgDocs>)> = Vec::new();
    for d in docs().iter() {
        let Some((org, rest)) = d.id.split_once('/') else {
            continue;
        };
        let app = rest.split(':').next().unwrap_or_default().to_string();
        if app == "drive" || app.is_empty() {
            continue;
        }
        let row = match apps.iter_mut().find(|(a, _)| *a == app) {
            Some(r) => r,
            None => {
                apps.push((app.clone(), Vec::new()));
                apps.last_mut().expect("just pushed")
            }
        };
        match row.1.iter_mut().find(|(o, _, _)| o == org) {
            Some(x) => {
                x.1 += 1;
                x.2 += d.bytes;
            }
            None => row.1.push((org.to_string(), 1, d.bytes)),
        }
    }
    apps.sort_by(|a, b| a.0.cmp(&b.0));
    rsx! {
        div { class: "pg",
            Head { title: "All orgs", note: counted(list.len(), "org") }
            if list.is_empty() {
                Nothing { icon: "Devices", words: "No orgs yet" }
            }
            div { class: "orgs",
                for o in list.iter() {
                    OrgCard { key: "{o}", org: o.clone(), here: o == &here }
                }
            }
            if !apps.is_empty() {
                h2 { "App documents" }
                div { class: "pgrows",
                    for (app , by_org) in apps {
                        div { key: "{app}", class: "pgrow",
                            img { src: icon("Widget"), alt: "", draggable: false }
                            div { class: "pgsays",
                                b { "{app_label(&app)}" }
                                div { class: "pgfolders",
                                    for (org , n , bytes) in by_org {
                                        OrgChip { key: "{org}", org, app: app.clone(), n, bytes, here: here.clone() }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn OrgChip(org: String, app: String, n: usize, bytes: u64, here: String) -> Element {
    let nav = use_nav();
    let ctx = use_drive();
    let (o, a) = (org.clone(), app.clone());
    let mut says = format!("{} · {}", org_label(&org), counted(n, "document"));
    // Documents just made are not counted in bytes yet: no size, not 0 B.
    if bytes > 0 {
        says = format!("{says} · {}", human(bytes));
    }
    rsx! {
        button {
            class: "pgchip",
            title: "{says}",
            onclick: move |_| {
                if o == here {
                    nav.go_home(Place::App(a.clone()));
                } else {
                    ctx.set_org(&o);
                }
            },
            span { "{says}" }
        }
    }
}

/// One org: its computers and projects, live from its registry.
#[component]
fn OrgCard(org: String, here: bool) -> Element {
    let nav = use_nav();
    let ctx = use_drive();
    let reg = use_doc(format!("{org}/drive:space"));
    let connected = use_connected();
    let mut all = use_signal(|| false);
    let r = reg.loro();
    let devices = space::devices(&r);
    let up = online(&reg);
    let live = devices.iter().filter(|d| up.contains(&d.id)).count();
    let projects = projects::projects(&r);
    let known = reg.synced() || !devices.is_empty();
    let mut holds = vec![counted(devices.len(), "computer")];
    if connected && !devices.is_empty() {
        holds.push(format!("{live} on"));
    }
    holds.push(counted(projects.len(), "project"));
    let o = org.clone();
    let named = if all() { projects.len() } else { NAMED };
    let more = projects.len().saturating_sub(named);
    rsx! {
        div { class: if here { "orgcard here" } else { "orgcard" },
            div { class: "orghead",
                b { "{org_label(&org)}" }
                if here {
                    span { class: "chip ok", "this org" }
                } else {
                    button { class: "primary ghost", onclick: move |_| ctx.set_org(&o), "Open" }
                }
            }
            span { class: "s1", if known { "{holds.join(\" · \")}" } else { "Loading…" } }
            for p in projects.iter().take(named) {
                {
                    let (id, org) = (p.id.clone(), org.clone());
                    rsx! {
                        button {
                            key: "{p.id}",
                            class: "orgproj",
                            onclick: move |_| {
                                if here {
                                    nav.go_home(Place::Project(id.clone()));
                                } else {
                                    nav.go_in(&org, Place::Project(id.clone()));
                                }
                            },
                            img { src: icon(project_icon(&p.kind)), alt: "" }
                            span { class: "orgpname", title: "{p.name}", "{p.name}" }
                            if !p.shared_with.is_empty() {
                                span { class: "snote", "shared with {p.shared_with.join(\", \")}" }
                            }
                        }
                    }
                }
            }
            if more > 0 {
                button { class: "orgproj more", onclick: move |_| all.set(true),
                    "+ {more} more"
                }
            }
        }
    }
}
