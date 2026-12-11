//! Making projects in tests, the way the apps do: as Task's shared project
//! documents on the node (`<org>/project:<id>`). A peer on the previous
//! version, whose projects are in the registry, is `drive_files::projects::legacy`.

use drive_files::projects::{self, ProjectAction};
use loro::LoroDoc;

use crate::rooms::Rooms;

/// Do `action` to its project's document in `org`, as an app would.
pub async fn act(rooms: &Rooms, org: &str, action: ProjectAction) {
    let doc = projects::doc_id(org, &action.project().0);
    rooms
        .edit(&doc, "t", move |d| {
            projects::act(&LoroDoc::new(), d, &action).expect("the action is allowed")
        })
        .await;
}

/// Make a project in `org`; its id.
pub async fn project(rooms: &Rooms, org: &str, name: &str, kind: &str) -> String {
    let make = projects::new_project(name, kind);
    let id = make.project().0.clone();
    act(rooms, org, make).await;
    id
}

/// Add a part of `space`'s location (empty: `org`'s own) to a project; its id.
pub async fn part(
    rooms: &Rooms,
    org: &str,
    project: &str,
    label: &str,
    space: &str,
    location: &str,
    path: &str,
) -> String {
    let (id, add) = projects::new_part(project, label, space, location, path);
    act(rooms, org, add).await;
    id
}

/// Share a project with another org, or stop.
pub async fn share(rooms: &Rooms, org: &str, project: &str, with: &str, on: bool) {
    let id = projects::ProjectId(project.to_string());
    act(
        rooms,
        org,
        ProjectAction::ShareWith {
            id,
            org: with.to_string(),
            on,
        },
    )
    .await;
}

/// Put an app document in a project.
pub async fn link(rooms: &Rooms, org: &str, project: &str, doc: &str) {
    let id = projects::ProjectId(project.to_string());
    act(
        rooms,
        org,
        ProjectAction::LinkDoc {
            id,
            doc: doc.to_string(),
            on: true,
        },
    )
    .await;
}
