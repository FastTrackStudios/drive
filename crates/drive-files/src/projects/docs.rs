//! Projects as Task's shared project documents: one Loro document per
//! project, `<org>/project:<id>`, whose `core` and `files` sections Drive
//! writes (and whose `work` section is Task's, left alone).
//!
//! What a runtime holds is a [`Docs`] (project id -> its document, whatever
//! carries it: the agent's client, the app's, the node's rooms) next to the
//! space's registry, which may still hold the old `projects` map
//! ([`super::legacy`]). Reading is [`projects`]: both, a document winning
//! over the map for the same id, and a deleted project (a mark in its
//! document) hiding the map's. Writing is [`act`]: one
//! [`project::ProjectAction`] to one project's document, which moves the
//! project there first if the map still holds it ([`migrate`]). Nothing
//! writes the map and nothing deletes it.
//!
//! Every function here is pure over the documents it is given: the caller
//! opens them and commits what [`act`] or [`migrate`] changed.

use std::collections::BTreeMap;

use loro::{LoroDoc, LoroValue, ValueOrContainer};
use project::{App, Portfolio, Project as Shared};
use project_document::{PREFIX, document_name, project_of, read, write};
use serde_json::json;

pub use project::{PartId, ProjectAction, ProjectError, ProjectId};

use super::{Part, Project, legacy};

/// An org's project documents as a runtime holds them: project id -> its
/// document.
pub type Docs = BTreeMap<String, LoroDoc>;

/// What an org's project documents' ids start with, after `<org>/`.
pub const DOC_PREFIX: &str = PREFIX;

/// The id of project `id`'s document in `org`: `<org>/project:<id>`.
pub fn doc_id(org: &str, id: &str) -> String {
    format!("{org}/{}", document_name(&ProjectId(id.to_string())))
}

/// What lists an org's project documents: `<org>/project:`.
pub fn doc_prefix(org: &str) -> String {
    format!("{org}/{PREFIX}")
}

/// The project a document id of `org` is the document of, if it is one.
pub fn project_of_doc(org: &str, doc: &str) -> Option<String> {
    let rest = doc.strip_prefix(org)?.strip_prefix('/')?;
    project_of(rest).map(|id| id.0)
}

/// What a project document says.
#[derive(Clone, Debug, PartialEq)]
pub enum Held {
    /// A project.
    Live(Box<Project>),
    /// A project that was deleted: the document stays (a document cannot be
    /// un-synced) and says so on every device.
    Removed,
}

/// Where a document stands, for writing.
enum State {
    /// Nothing written (or not arrived yet).
    Absent,
    Removed,
    Live(Box<Shared>),
}

fn state(doc: &LoroDoc) -> State {
    let removed = matches!(
        doc.get_map("core").get("removed"),
        Some(ValueOrContainer::Value(LoroValue::Bool(true)))
    );
    if removed {
        State::Removed
    } else {
        read(doc).map_or(State::Absent, |p| State::Live(Box::new(p)))
    }
}

/// What `doc` says about its project: `None` while nothing is written to it.
pub fn held(doc: &LoroDoc) -> Option<Held> {
    match state(doc) {
        State::Absent => None,
        State::Removed => Some(Held::Removed),
        State::Live(p) => Some(Held::Live(Box::new(view(&p)))),
    }
}

/// Drive's view of a shared project: the parts by label, the sets sorted.
pub fn view(project: &Shared) -> Project {
    Project {
        id: project.core.id.0.clone(),
        name: project.core.name.clone(),
        kind: project.core.kind.clone(),
        created: project.core.created,
        parts: project
            .parts()
            .into_iter()
            .map(|part| Part {
                id: part.id.0.clone(),
                label: part.label.clone(),
                space: part.space.clone(),
                location: part.location.clone(),
                path: part.path.clone(),
                available: part.available,
            })
            .collect(),
        docs: project.core.docs.iter().cloned().collect(),
        shared_with: project.files.shared_with.iter().cloned().collect(),
    }
}

/// A project of the old map as the shared project (its work just started).
fn shared(old: &Project) -> Shared {
    let mut project = Shared::new(ProjectId(old.id.clone()), &old.name, &old.kind, old.created);
    project.core.docs = old.docs.iter().cloned().collect();
    project.files.shared_with = old.shared_with.iter().cloned().collect();
    for part in &old.parts {
        let made = project::Part::new(&part.id, &part.label, &part.location, &part.path)
            .in_space(&part.space);
        project.files.parts.insert(
            made.id.clone(),
            project::Part {
                available: part.available,
                ..made
            },
        );
    }
    project
}

/// The projects of an org: its project documents, and the old map of its
/// registry for those with no document yet, by name (then id).
pub fn projects(registry: &LoroDoc, docs: &Docs) -> Vec<Project> {
    merge(
        legacy::projects(registry),
        docs.iter()
            .filter_map(|(id, doc)| Some((id.clone(), held(doc)?))),
    )
}

/// [`projects`] from the old map's projects and what each document said
/// (for a runtime that reads its documents one at a time, as the node does).
pub fn merge(old: Vec<Project>, held: impl IntoIterator<Item = (String, Held)>) -> Vec<Project> {
    let mut all: BTreeMap<String, Project> = old.into_iter().map(|p| (p.id.clone(), p)).collect();
    for (id, held) in held {
        match held {
            Held::Live(project) => {
                all.insert(project.id.clone(), *project);
            }
            Held::Removed => {
                all.remove(&id);
            }
        }
    }
    let mut out: Vec<Project> = all.into_values().collect();
    out.sort_by_key(|p| (p.name.to_lowercase(), p.id.clone()));
    out
}

/// The ids in the old map that have no document yet (not one written, nor
/// a deletion), given the documents the caller has opened for them.
pub fn unmigrated(registry: &LoroDoc, docs: &Docs) -> Vec<String> {
    legacy::projects(registry)
        .into_iter()
        .map(|p| p.id)
        .filter(|id| {
            docs.get(id)
                .is_none_or(|doc| matches!(state(doc), State::Absent))
        })
        .collect()
}

/// Move project `id` of the registry's old map into its document `doc`,
/// once: a document that already says something (a project, or its
/// deletion) is left as it is, so this is safe to run again and on every
/// peer. Two peers that do it at once write the same values into the same
/// fields, so their copies converge to one document. Returns whether it
/// wrote; the caller commits.
pub fn migrate(registry: &LoroDoc, doc: &LoroDoc, id: &str) -> bool {
    if !matches!(state(doc), State::Absent) {
        return false;
    }
    let Some(old) = legacy::project(registry, id) else {
        return false;
    };
    write(doc, None, Some(&shared(&old)));
    true
}

/// Do `action` to its project's document `doc`, as Drive: only the core and
/// files sections are written (a project's work is Task's), by
/// [`project::Portfolio::apply`]'s rule, so Drive refuses what Task would.
/// A project still in the registry's old map moves into `doc` first
/// ([`migrate`]). The caller commits `doc`.
///
/// # Errors
///
/// The contract's refusal: no such project, a part that is not there, a
/// name that is empty, and so on.
pub fn act(registry: &LoroDoc, doc: &LoroDoc, action: &ProjectAction) -> Result<(), ProjectError> {
    let id = action.project();
    if !matches!(action, ProjectAction::Create { .. }) {
        migrate(registry, doc, &id.0);
    }
    let before = match state(doc) {
        State::Live(project) => Some(*project),
        State::Absent | State::Removed => None,
    };
    let after = portfolio(before.as_ref()).apply(App::Drive, action)?;
    write(doc, before.as_ref(), after.get(id));
    Ok(())
}

/// The portfolio of the one project (or none).
fn portfolio(project: Option<&Shared>) -> Portfolio {
    let projects: BTreeMap<&ProjectId, &Shared> =
        project.map(|p| (p.id(), p)).into_iter().collect();
    serde_json::from_value(json!({ "projects": projects })).expect("a project makes a portfolio")
}

/// An action that makes a project with a new id (a random one, as ever)
/// and the kind `kind` (empty: `Project`).
pub fn new_project(name: &str, kind: &str) -> ProjectAction {
    ProjectAction::Create {
        id: ProjectId(crate::space::new_id()),
        name: name.to_string(),
        kind: kind.to_string(),
        created: crate::now_ms(),
    }
}

/// An action that adds a folder to project `project`: of `space`'s location
/// (empty: the project's own org), at `path`. Returns the part's new id.
pub fn new_part(
    project: &str,
    label: &str,
    space: &str,
    location: &str,
    path: &str,
) -> (String, ProjectAction) {
    let id = crate::space::new_id();
    let part = project::Part::new(&id, label, location, path).in_space(space);
    (
        id,
        ProjectAction::AddPart {
            id: ProjectId(project.to_string()),
            part,
        },
    )
}
