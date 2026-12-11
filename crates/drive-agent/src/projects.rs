//! The org's projects as this agent holds them: Task's shared project
//! documents (`<org>/project:<id>`), kept open next to the registry that may
//! still hold the old `projects` map (`drive_files::projects`).
//!
//! Reading is [`Agent::projects`], from what is open here; the project
//! documents the node holds are kept open by the client (`Drive::follow`:
//! the node says when one is made, on any device) and waited for once when
//! the agent starts ([`Agent::refresh_projects`]). Writing is
//! [`Agent::act_project`]: one `ProjectAction` to one project's document,
//! which moves the project out of the old map first if it is still there.

use std::collections::BTreeSet;
use std::time::Duration;

use drive_files::projects::{self, Docs, Project, ProjectAction, ProjectError};
use loro::LoroDoc;

use crate::agent::Agent;

/// How long to wait for the node's answer to a listing, or for a project
/// document's copy, before going on with what this device has.
const WAIT: Duration = Duration::from_secs(4);

impl Agent {
    /// The org this agent's space is.
    pub fn org(&self) -> String {
        self.space_id
            .strip_suffix("/drive:space")
            .unwrap_or_default()
            .to_string()
    }

    /// The project documents open here: project id -> document.
    pub fn project_docs(&self) -> Docs {
        let org = self.org();
        self.drive
            .opened(&projects::doc_prefix(&org))
            .into_iter()
            .filter_map(|(id, doc)| Some((projects::project_of_doc(&org, &id)?, doc)))
            .collect()
    }

    /// The org's projects: its project documents, and the registry's old
    /// map for those with no document yet.
    pub fn projects(&self) -> Vec<Project> {
        projects::projects(&self.space, &self.project_docs())
    }

    /// Open every project document of the org the node holds (or, offline,
    /// this device keeps a copy of), and wait a moment for their contents.
    pub async fn refresh_projects(&self) {
        let org = self.org();
        let prefix = projects::doc_prefix(&org);
        let mut ids: BTreeSet<String> = self.drive.kept(&prefix).into_iter().collect();
        if let Some(listed) = self.drive.listed(&prefix, WAIT).await {
            ids.extend(listed.into_iter().map(|d| d.id));
        }
        self.open_projects(&org, ids).await;
    }

    /// Open project documents by their document ids, and wait for the node's
    /// copy of each (up to [`WAIT`] in all, and not at all offline).
    async fn open_projects(&self, org: &str, ids: BTreeSet<String>) {
        let mut opened = Vec::new();
        for id in ids {
            if projects::project_of_doc(org, &id).is_some() {
                self.drive.open(&id).await;
                opened.push(id);
            }
        }
        if self.drive.is_online() {
            let _ = tokio::time::timeout(WAIT, async {
                for id in &opened {
                    self.drive.synced(id).await;
                }
            })
            .await;
        }
    }

    /// Another org's projects, as far as this device can see them: its
    /// registry and the project documents of it the node lets this device
    /// read (what a project shared with this org, or a lend, is for).
    pub async fn projects_of(&self, org: &str) -> Vec<Project> {
        if org == self.org() {
            return self.projects();
        }
        let registry_id = drive_files::space_doc(org);
        let registry = self.drive.open(&registry_id).await;
        // Refused or offline: what this device has of it, if anything.
        let _ = tokio::time::timeout(Duration::from_secs(5), self.drive.synced(&registry_id)).await;
        let prefix = projects::doc_prefix(org);
        let mut ids: BTreeSet<String> = self.drive.kept(&prefix).into_iter().collect();
        if let Some(listed) = self.drive.listed(&prefix, WAIT).await {
            ids.extend(listed.into_iter().map(|d| d.id));
        }
        self.open_projects(org, ids).await;
        let docs: Docs = self
            .drive
            .opened(&prefix)
            .into_iter()
            .filter_map(|(id, doc)| Some((projects::project_of_doc(org, &id)?, doc)))
            .collect();
        projects::projects(&registry, &docs)
    }

    /// One project's document of this org, opened (and its copy waited for
    /// a moment when online, so a project another device already moved is
    /// not moved again from a stale view).
    async fn project_doc(&self, id: &str) -> (String, LoroDoc) {
        let doc_id = projects::doc_id(&self.org(), id);
        let doc = self.drive.open(&doc_id).await;
        if self.drive.is_online() {
            let _ = tokio::time::timeout(WAIT, self.drive.synced(&doc_id)).await;
        }
        (doc_id, doc)
    }

    /// Do `action` to its project, as Drive: committed and sent.
    ///
    /// # Errors
    ///
    /// The contract's refusal (no such project, no such part, an empty name).
    pub async fn act_project(&self, action: &ProjectAction) -> Result<(), ProjectError> {
        let (doc_id, doc) = self.project_doc(&action.project().0).await;
        projects::act(&self.space, &doc, action)?;
        self.drive.commit(&doc_id);
        Ok(())
    }

    /// Move every project still in the registry's old map into its own
    /// document (`drive projects migrate`). Safe to run again, and on every
    /// device at once: what a project's document already says is left as
    /// it is. Returns the ids it moved.
    pub async fn migrate_projects(&self) -> Vec<String> {
        self.refresh_projects().await;
        let mut moved = Vec::new();
        for id in projects::unmigrated(&self.space, &self.project_docs()) {
            let (doc_id, doc) = self.project_doc(&id).await;
            if projects::migrate(&self.space, &doc, &id) {
                self.drive.commit(&doc_id);
                moved.push(id);
            }
        }
        moved
    }
}

/// `drive projects` lists the org's projects; `drive projects migrate`
/// moves those still in the registry's old map into their documents.
pub async fn command(dir: &std::path::Path, args: &[String]) -> Result<(), String> {
    let a = crate::start(dir).await?;
    match args.get(1).map(String::as_str) {
        None | Some("ls" | "list") => {
            for p in a.projects() {
                crate::out(format!(
                    "{}  {}  ({}, {} parts)",
                    p.id,
                    p.name,
                    p.kind,
                    p.parts.len()
                ));
            }
        }
        Some("migrate") => {
            let moved = a.migrate_projects().await;
            crate::settle(&a).await;
            for id in &moved {
                crate::out(format!("moved {id}"));
            }
            crate::out(format!(
                "{} project(s) moved into their own documents; the registry's old map is left as it was",
                moved.len()
            ));
        }
        Some(other) => return Err(format!("projects [migrate], not {other}")),
    }
    Ok(())
}

#[cfg(test)]
mod tests;
