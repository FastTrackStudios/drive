//! The org's projects in the app: Task's shared project documents
//! (`<org>/project:<id>`), live, next to the registry that may still hold
//! the old `projects` map (`drive_files::projects`).
//!
//! A component asks [`use_projects`] with the registry's document it already
//! has; reading the set subscribes it to the registry and to every project
//! document, so a project made or changed on any device redraws it.
//! Writing is [`Projects::act`]: one action to one project's document,
//! which moves the project out of the old map first if it is still there.

use dioxus::prelude::*;
use drive_dioxus::{Doc, DriveCtx, use_drive, use_open_docs};
use drive_files::projects::{self, Docs, Project, ProjectAction, ProjectError};

/// The org's projects: its registry and its project documents.
#[derive(Clone)]
pub struct Projects {
    reg: Doc,
    docs: Vec<Doc>,
    ctx: DriveCtx,
}

/// The projects of the org whose registry is `reg`, kept live.
pub fn use_projects(reg: &Doc) -> Projects {
    let ctx = use_drive();
    let org = org_of(reg);
    let docs = use_open_docs(projects::doc_prefix(&org));
    Projects {
        reg: reg.clone(),
        docs,
        ctx,
    }
}

fn org_of(reg: &Doc) -> String {
    reg.id
        .strip_suffix("/drive:space")
        .unwrap_or_default()
        .to_string()
}

impl Projects {
    /// The project documents, by project id (reading subscribes).
    pub fn docs(&self) -> Docs {
        let org = org_of(&self.reg);
        self.docs
            .iter()
            .filter_map(|doc| Some((projects::project_of_doc(&org, &doc.id)?, doc.loro())))
            .collect()
    }

    /// Every project, by name (reading subscribes).
    pub fn list(&self) -> Vec<Project> {
        projects::projects(&self.reg.loro(), &self.docs())
    }

    /// One project (reading subscribes).
    pub fn get(&self, id: &str) -> Option<Project> {
        self.list().into_iter().find(|p| p.id == id)
    }

    /// Do `action` to its project, committed and sent.
    ///
    /// # Errors
    ///
    /// The contract's refusal (no such project, an empty name).
    pub fn act(&self, action: &ProjectAction) -> Result<(), ProjectError> {
        let org = org_of(&self.reg);
        let id = &action.project().0;
        let doc = self
            .docs
            .iter()
            .find(|doc| projects::project_of_doc(&org, &doc.id).as_deref() == Some(id))
            .cloned()
            .unwrap_or_else(|| self.ctx.doc(&projects::doc_id(&org, id)));
        let reg = self.reg.peek();
        doc.edit(|d| projects::act(&reg, d, action))
    }

    /// Make a project; its id.
    pub fn create(&self, name: &str, kind: &str) -> Option<String> {
        let make = projects::new_project(name, kind);
        self.act(&make).ok()?;
        Some(make.project().0.clone())
    }
}
