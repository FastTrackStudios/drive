//! The agent's projects: documents beside the registry's old map, over a
//! real node and two devices of one space.

use drive_files::projects::{self, legacy};

use crate::adopt::tests::{device, node, wait_until};

#[tokio::test(flavor = "multi_thread")]
async fn a_project_made_here_is_a_document_every_device_gets_and_the_old_map_is_not_written() {
    let (url, _node) = node().await;
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = device(&url, da.path(), "studio", "Studio PC").await;
    let b = device(&url, db.path(), "laptop", "Laptop").await;

    let make = projects::new_project("Amazing Grace", "MusicRecording");
    let id = make.project().0.clone();
    a.act_project(&make).await.unwrap();
    let (part, add) = projects::new_part(&id, "Audio", "", "engineer", "AG");
    a.act_project(&add).await.unwrap();

    let reader = b.clone();
    wait_until("the project reaches the other device", move || {
        reader
            .projects()
            .iter()
            .any(|p| p.name == "Amazing Grace" && p.parts.len() == 1)
    })
    .await;
    // It is a document of the org, and nothing went into the registry's map.
    assert!(
        a.drive
            .opened(&projects::doc_prefix(&a.org()))
            .iter()
            .any(|(doc, _)| doc.ends_with(&id))
    );
    assert!(legacy::projects(&a.space).is_empty());
    assert!(legacy::projects(&b.space).is_empty());
    assert_eq!(b.projects()[0].parts[0].id, part);

    // A change on the other device comes back; a refused one changes nothing.
    b.act_project(&projects::ProjectAction::Rename {
        id: projects::ProjectId(id.clone()),
        name: "Grace".into(),
    })
    .await
    .unwrap();
    let writer = a.clone();
    wait_until("the rename reaches the first device", move || {
        writer.projects()[0].name == "Grace"
    })
    .await;
    let refused = a
        .act_project(&projects::ProjectAction::Rename {
            id: projects::ProjectId(id),
            name: " ".into(),
        })
        .await;
    assert!(refused.is_err());
    assert_eq!(a.projects()[0].name, "Grace");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_old_registry_project_is_listed_moved_once_and_still_seen_by_an_old_device() {
    let (url, _node) = node().await;
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = device(&url, da.path(), "studio", "Studio PC").await;
    let b = device(&url, db.path(), "laptop", "Laptop").await;

    // A device on the previous version made a project in the registry.
    let old = legacy::add_project(&a.space, "Old Song", "MusicRecording").unwrap();
    legacy::add_part(&a.space, &old, "Charts", "engineer", "Charts").unwrap();
    a.commit_space();
    let reader = b.clone();
    wait_until("the old project reaches the other device", move || {
        reader.projects().iter().any(|p| p.name == "Old Song")
    })
    .await;
    assert!(
        a.projects().iter().any(|p| p.name == "Old Song"),
        "listed from the map"
    );
    assert!(
        a.drive.opened(&projects::doc_prefix(&a.org())).is_empty(),
        "no document yet"
    );

    // `drive projects migrate`: moved once; again, nothing.
    assert_eq!(a.migrate_projects().await, std::slice::from_ref(&old));
    assert!(a.migrate_projects().await.is_empty());
    let after = a.projects();
    assert_eq!(after.len(), 1, "listed once");
    assert_eq!(
        (after[0].name.as_str(), after[0].parts.len()),
        ("Old Song", 1)
    );

    // The map is as the old device left it, here and on the other device: a
    // peer still on the previous version sees the project it had.
    assert_eq!(legacy::projects(&a.space).len(), 1);
    let other = b.clone();
    wait_until("the other device has the document", move || {
        other
            .drive
            .opened(&projects::doc_prefix(&other.org()))
            .len()
            == 1
    })
    .await;
    assert_eq!(legacy::projects(&b.space)[0].name, "Old Song");
    assert_eq!(b.projects().len(), 1);

    // Another change to the moved project is the document's, not the map's.
    a.act_project(&projects::ProjectAction::Rename {
        id: projects::ProjectId(old.clone()),
        name: "New Name".into(),
    })
    .await
    .unwrap();
    assert_eq!(legacy::projects(&a.space)[0].name, "Old Song");
    let other = b.clone();
    wait_until("the rename reaches the other device", move || {
        other.projects()[0].name == "New Name"
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_devices_moving_the_same_old_project_at_once_end_with_one_document() {
    let (url, _node) = node().await;
    let (da, db) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = device(&url, da.path(), "studio", "Studio PC").await;
    let b = device(&url, db.path(), "laptop", "Laptop").await;
    let old = legacy::add_project(&a.space, "Old Song", "MusicRecording").unwrap();
    legacy::add_part(&a.space, &old, "Charts", "engineer", "Charts").unwrap();
    legacy::share_with_org(&a.space, &old, "band", true).unwrap();
    a.commit_space();
    let (reader, id) = (b.clone(), old.clone());
    wait_until("the old project reaches the other device", move || {
        legacy::project(&reader.space, &id)
            .is_some_and(|p| p.parts.len() == 1 && p.shared_with == ["band"])
    })
    .await;

    let (moved_a, moved_b) = tokio::join!(a.migrate_projects(), b.migrate_projects());
    // Each may have moved it before hearing of the other's; the result is one project.
    assert!(moved_a.len() + moved_b.len() >= 1);
    let (ra, rb) = (a.clone(), b.clone());
    wait_until("both devices hold the same single project", move || {
        let (pa, pb) = (ra.projects(), rb.projects());
        pa.len() == 1 && pa == pb && pa[0].parts.len() == 1 && pa[0].shared_with == ["band"]
    })
    .await;
    assert_eq!(a.drive.opened(&projects::doc_prefix(&a.org())).len(), 1);
    assert_eq!(b.drive.opened(&projects::doc_prefix(&b.org())).len(), 1);
}
