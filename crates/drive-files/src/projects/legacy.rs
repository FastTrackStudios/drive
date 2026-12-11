//! The registry's `projects` map: where every project lived before they
//! moved onto Task's shared project document ([`super::docs`]).
//!
//! **Read, never written** by the apps: a peer still on the previous version
//! keeps writing it, and a project nobody has touched since lives only here
//! until it is migrated ([`super::migrate`]). The writers below are what such
//! a peer does; they exist only for tests (and the `legacy-writers` feature
//! they turn on), so a test can stand in for an old peer. Nothing deletes the
//! map.
//!
//! Layout, in the space's registry: `projects`: id -> { id, name, kind,
//! created, parts: part id -> { id, label, space, location, path,
//! available }, docs: doc id -> true, shared_with: org -> true }.

use loro::{LoroDoc, LoroMap, LoroValue, ValueOrContainer};

use super::{Part, Project, child, n, s};

#[cfg(any(test, feature = "legacy-writers"))]
fn project_map(doc: &LoroDoc, id: &str) -> loro::LoroResult<LoroMap> {
    doc.get_map("projects").ensure_mergeable_map(id)
}

#[cfg(any(test, feature = "legacy-writers"))]
/// Start a project; returns its id.
pub fn add_project(doc: &LoroDoc, name: &str, kind: &str) -> loro::LoroResult<String> {
    let id = crate::space::new_id();
    let m = project_map(doc, &id)?;
    m.insert("id", id.as_str())?;
    m.insert("name", name)?;
    m.insert("kind", if kind.is_empty() { "Project" } else { kind })?;
    m.insert("created", crate::now_ms())?;
    Ok(id)
}

#[cfg(any(test, feature = "legacy-writers"))]
pub fn rename_project(doc: &LoroDoc, id: &str, name: &str) -> loro::LoroResult<()> {
    project_map(doc, id)?.insert("name", name)
}

#[cfg(any(test, feature = "legacy-writers"))]
pub fn remove_project(doc: &LoroDoc, id: &str) -> loro::LoroResult<()> {
    doc.get_map("projects").delete(id)
}

#[cfg(any(test, feature = "legacy-writers"))]
/// Add a folder to a project; returns the part's id.
pub fn add_part(
    doc: &LoroDoc,
    project: &str,
    label: &str,
    location: &str,
    path: &str,
) -> loro::LoroResult<String> {
    add_part_in(doc, project, label, "", location, path)
}

#[cfg(any(test, feature = "legacy-writers"))]
/// Add a folder of another org's location (`space`; empty: the project's
/// own) to a project; returns the part's id. The other org lends it with
/// [`lend`] in its own registry, so the project's people can read it.
pub fn add_part_in(
    doc: &LoroDoc,
    project: &str,
    label: &str,
    space: &str,
    location: &str,
    path: &str,
) -> loro::LoroResult<String> {
    let id = crate::space::new_id();
    let m = project_map(doc, project)?
        .ensure_mergeable_map("parts")?
        .ensure_mergeable_map(&id)?;
    m.insert("id", id.as_str())?;
    m.insert("label", label)?;
    if !space.is_empty() {
        m.insert("space", space)?;
    }
    m.insert("location", location)?;
    m.insert("path", path.trim_matches('/'))?;
    m.insert("available", false)?;
    Ok(id)
}

#[cfg(any(test, feature = "legacy-writers"))]
pub fn set_part_available(
    doc: &LoroDoc,
    project: &str,
    part: &str,
    on: bool,
) -> loro::LoroResult<()> {
    project_map(doc, project)?
        .ensure_mergeable_map("parts")?
        .ensure_mergeable_map(part)?
        .insert("available", on)
}

#[cfg(any(test, feature = "legacy-writers"))]
pub fn remove_part(doc: &LoroDoc, project: &str, part: &str) -> loro::LoroResult<()> {
    let parts = project_map(doc, project)?.ensure_mergeable_map("parts")?;
    if parts.get(part).is_some() {
        parts.delete(part)?;
    }
    Ok(())
}

#[cfg(any(test, feature = "legacy-writers"))]
/// Put an app document in a project (or take it out).
pub fn link_doc(doc: &LoroDoc, project: &str, doc_id: &str, on: bool) -> loro::LoroResult<()> {
    let docs = project_map(doc, project)?.ensure_mergeable_map("docs")?;
    if on {
        docs.insert(doc_id, true)?;
    } else if docs.get(doc_id).is_some() {
        docs.delete(doc_id)?;
    }
    Ok(())
}

#[cfg(any(test, feature = "legacy-writers"))]
/// Share a project with another org (or stop).
pub fn share_with_org(doc: &LoroDoc, project: &str, org: &str, on: bool) -> loro::LoroResult<()> {
    let with = project_map(doc, project)?.ensure_mergeable_map("shared_with")?;
    if on {
        with.insert(org, true)?;
    } else if with.get(org).is_some() {
        with.delete(org)?;
    }
    Ok(())
}

/// Every project of the old map, by name.
pub fn projects(doc: &LoroDoc) -> Vec<Project> {
    let map = doc.get_map("projects");
    let mut out: Vec<Project> = map
        .keys()
        .filter_map(|k| child(&map, &k))
        .map(|m| of(&m))
        .filter(|p| !p.id.is_empty())
        .collect();
    out.sort_by_key(|p| p.name.to_lowercase());
    out
}

/// One project of the old map.
pub fn project(doc: &LoroDoc, id: &str) -> Option<Project> {
    let map = doc.get_map("projects");
    child(&map, id).map(|m| of(&m)).filter(|p| !p.id.is_empty())
}

fn of(m: &LoroMap) -> Project {
    let mut parts: Vec<Part> = child(m, "parts")
        .map(|p| {
            p.keys()
                .filter_map(|k| child(&p, &k))
                .map(|x| Part {
                    id: s(&x, "id"),
                    label: s(&x, "label"),
                    space: s(&x, "space"),
                    location: s(&x, "location"),
                    path: s(&x, "path"),
                    available: matches!(
                        x.get("available"),
                        Some(ValueOrContainer::Value(LoroValue::Bool(true)))
                    ),
                })
                .filter(|x| !x.id.is_empty())
                .collect()
        })
        .unwrap_or_default();
    parts.sort_by(|a, b| a.label.cmp(&b.label).then_with(|| a.id.cmp(&b.id)));
    let keys = |name: &str| -> Vec<String> {
        let mut keys: Vec<String> = child(m, name)
            .map(|d| d.keys().map(|k| k.to_string()).collect())
            .unwrap_or_default();
        keys.sort();
        keys
    };
    Project {
        id: s(m, "id"),
        name: s(m, "name"),
        kind: s(m, "kind"),
        created: n(m, "created"),
        parts,
        docs: keys("docs"),
        shared_with: keys("shared_with"),
    }
}
