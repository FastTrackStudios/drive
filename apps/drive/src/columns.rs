//! The column view: every folder above the open one as a column of its
//! folders, the way taken lit, with the open folder's files beside them. A
//! press on any folder in any column goes there.

use dioxus::prelude::*;
use drive_dioxus::use_doc;
use drive_files::{adopt, files_doc, space, space_doc, tree};
use loro::LoroDoc;

use crate::browser::{folders_of, icon};
use crate::carry::Carry;
use crate::items::natural;
use crate::nav::{Place, use_nav};
use crate::shell::use_crumbs;

/// Whether a place is a folder with folders above it.
pub fn has_columns(p: &Place) -> bool {
    matches!(
        p,
        Place::Drive(_) | Place::Adopted(_) | Place::Location { .. } | Place::Volume { .. }
    )
}

/// A folder in a column: its name and where it goes.
#[derive(Clone, Debug, PartialEq)]
struct Step {
    name: String,
    to: Place,
}

impl Step {
    fn new(name: impl Into<String>, to: Place) -> Self {
        Self {
            name: name.into(),
            to,
        }
    }

    /// What tells it from the other folders of a column.
    fn id(&self) -> String {
        format!("{} {:?}", self.name, self.to)
    }
}

/// The columns of the folders above where the tab is, the nearest first
/// (the box is laid out from its right end, so that one is always in view).
#[component]
pub fn Above(space: String) -> Element {
    let nav = use_nav();
    let steps: Vec<Step> = use_crumbs(&space, &(nav.place)())
        .into_iter()
        .filter_map(|(name, to)| to.map(|to| Step { name, to }))
        .collect();
    let columns: Vec<(Step, Step)> = steps
        .iter()
        .cloned()
        .zip(steps.iter().skip(1).cloned())
        .collect();
    // At the top there are none: the empty box keeps their place in the
    // tab's grid, or the files would land in it.
    rsx! {
        div { class: "above",
            for (i , (from , way)) in columns.into_iter().enumerate().rev() {
                Column { key: "{i} {from.id()}", space: space.clone(), from, way }
            }
        }
    }
}

/// The folders in `from`, with `way` lit.
#[component]
fn Column(space: String, from: Step, way: Step) -> Element {
    let files = use_doc(files_doc(&space));
    let registry = use_doc(space_doc(&space));
    let known = near(&files.loro(), &registry.loro(), &from.to);
    // What only the node or the computer itself can list.
    let ask = match &from.to {
        _ if known.is_some() => None,
        Place::Adopted(path) => {
            let all = adopt::adoptions(&registry.loro());
            let at = adopt::place(&all, path);
            let inside = match &at {
                adopt::Place::Inside { adoption, .. } => Some(adoption.location.clone()),
                _ => None,
            };
            inside.zip(at.location_path())
        }
        Place::Location { loc, path } => Some((loc.clone(), path.clone())),
        _ => None,
    };
    let (at, place) = (space.clone(), from.to.clone());
    let asked = use_resource(use_reactive!(|(at, place, ask)| async move {
        far(&at, &place, ask).await
    }));
    let mut steps = known.or_else(|| asked.read().clone()).unwrap_or_default();
    // Lit from the start, before the others have come.
    if !steps.iter().any(|s| s.to == way.to) {
        steps.push(way.clone());
    }
    steps.sort_by(|a, b| natural(&a.name, &b.name));
    rsx! {
        div { class: "column", role: "group", "aria-label": "{from.name}",
            for step in steps {
                Folder { key: "{step.id()}", space: space.clone(), on: step.to == way.to, step }
            }
        }
    }
}

#[component]
fn Folder(space: String, step: Step, on: bool) -> Element {
    let nav = use_nav();
    let carry = use_context::<Carry>();
    let lit = carry.lit(&space, &step.to);
    let (to, over) = (step.to.clone(), step.to.clone());
    rsx! {
        button {
            class: format!(
                "colrow{}{}",
                if on { " on" } else { "" },
                if lit { " into" } else { "" }
            ),
            title: "{step.name}",
            "aria-current": if on { "true" } else { "false" },
            onmounted: move |e: MountedEvent| async move {
                if on {
                    let _ = e.data().scroll_to(ScrollBehavior::Instant).await;
                }
            },
            onpointermove: move |_| {
                if nav.within.peek().is_none() {
                    carry.over(&space, &over);
                }
            },
            onclick: move |_| nav.go(to.clone()),
            img { class: "sicon", src: icon("Folder"), alt: "", draggable: false }
            span { class: "slabel", "{step.name}" }
            span { class: "sep", "›" }
        }
    }
}

/// The folders in `place` as far as the documents here tell (the Drive
/// tree, a computer's folders); `None`: the node has to be asked.
fn near(files: &LoroDoc, registry: &LoroDoc, place: &Place) -> Option<Vec<Step>> {
    match place {
        Place::Computer(id) => Some(
            space::locations(registry)
                .into_iter()
                .filter(|l| {
                    if l.storage.is_empty() {
                        l.device == *id
                    } else {
                        l.storage == *id
                    }
                })
                .map(|l| {
                    Step::new(
                        l.name,
                        Place::Location {
                            loc: l.id,
                            path: String::new(),
                        },
                    )
                })
                .collect(),
        ),
        Place::Drive(folder) => {
            let at = folder.as_deref().and_then(tree::parse_id);
            let path = at.map(|id| tree::path_of(files, id)).unwrap_or_default();
            let added = adopt::names_in(&adopt::adoptions(registry), &path);
            // As in the folder itself: an adopted folder hides one of its name.
            let mut steps: Vec<Step> = tree::children(files, at)
                .into_iter()
                .filter(|e| e.dir && !added.iter().any(|(n, point)| *point && *n == e.name))
                .map(|e| Step::new(e.name, Place::Drive(Some(tree::id_string(e.id)))))
                .collect();
            for (name, _) in added {
                if !steps.iter().any(|s| s.name == name) {
                    let to = Place::Adopted(adopt::join(&path, &name));
                    steps.push(Step::new(name, to));
                }
            }
            Some(steps)
        }
        Place::Adopted(path) => {
            let all = adopt::adoptions(registry);
            if let adopt::Place::Inside { .. } = adopt::place(&all, path) {
                return None;
            }
            let names = adopt::names_in(&all, path).into_iter();
            Some(
                names
                    .map(|(name, _)| {
                        let to = Place::Adopted(adopt::join(path, &name));
                        Step::new(name, to)
                    })
                    .collect(),
            )
        }
        _ => None,
    }
}

/// The folders in `place` as the node (or the computer, through it) lists
/// them; `inside` is the location and the path of an adopted folder.
async fn far(space: &str, place: &Place, inside: Option<(String, String)>) -> Vec<Step> {
    match place {
        Place::Volume { device, root, path } => {
            let names = crate::browse::folders_of(space, device, root, path).await;
            names
                .into_iter()
                .map(|name| {
                    let to = Place::Volume {
                        device: device.clone(),
                        root: root.clone(),
                        path: adopt::join(path, &name),
                    };
                    Step::new(name, to)
                })
                .collect()
        }
        Place::Location { .. } | Place::Adopted(_) => {
            let Some((loc, path)) = inside else {
                return Vec::new();
            };
            let names = folders_of(space, &loc, &path).await;
            names
                .into_iter()
                .map(|name| {
                    let to = match place {
                        Place::Adopted(at) => Place::Adopted(adopt::join(at, &name)),
                        _ => Place::Location {
                            loc: loc.clone(),
                            path: adopt::join(&path, &name),
                        },
                    };
                    Step::new(name, to)
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_folders_column_has_its_folders_and_the_adopted_ones() {
        let (files, registry) = (LoroDoc::new(), LoroDoc::new());
        let songs = tree::mkdir(&files, None, "Songs").expect("made");
        tree::mkdir(&files, Some(songs), "Demos").expect("made");
        let steps = near(&files, &registry, &Place::Drive(None)).expect("known here");
        let names: Vec<&str> = steps.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Songs"]);
        let inside = near(&files, &registry, &steps[0].to).expect("known here");
        assert_eq!(inside[0].name, "Demos");
        assert_eq!(
            near(
                &files,
                &registry,
                &Place::Location {
                    loc: "l".into(),
                    path: String::new()
                }
            ),
            None,
            "a computer's folder is asked for"
        );
    }
}
