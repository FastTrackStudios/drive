//! A location's ignore list, end to end in one process: a node and a
//! device. Ignoring a folder drops it from the index, the node's copy
//! (search) and what is kept available; taking it back brings it back.
//! No file of the folder is touched.

use drive_files::{projects, space};

use super::*;
use crate::adopt::tests::{device, node, snapshot};

fn args(s: &str) -> Vec<String> {
    s.split_whitespace().map(str::to_string).collect()
}

#[test]
fn the_commands_parse() {
    assert_eq!(
        parse(&args("location ignore k8s hermes-hermes-backups/ *.log")),
        Ok(Ask::Ignore(
            "k8s".into(),
            vec!["hermes-hermes-backups/".into(), "*.log".into()]
        ))
    );
    assert_eq!(
        parse(&args("location unignore k8s /cache/")),
        Ok(Ask::Unignore("k8s".into(), vec!["/cache/".into()]))
    );
    assert_eq!(
        parse(&args("location ignores k8s")),
        Ok(Ask::Show("k8s".into()))
    );
    assert!(parse(&args("location ignore k8s")).is_err(), "no pattern");
    assert!(parse(&args("location ignore")).is_err(), "no location");
    assert!(parse(&args("location ignores k8s x/")).is_err());
    assert!(parse(&args("location ignore k8s #comment")).is_err());
}

async fn found(a: &Agent, words: &str) -> usize {
    let (node, space_name) = {
        let c = a.cfg.lock().unwrap();
        (c.node_http(), c.space.clone())
    };
    let v: serde_json::Value = a
        .http()
        .get(format!("{node}/search?space={space_name}&q={words}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    v["results"].as_array().map_or(0, Vec::len)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ignored_folder_leaves_the_index_and_comes_back() {
    let (url, _node_dir) = node().await;
    let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = device(&url, dir.path(), "starcommand", "Starcommand").await;
    let root = disk.path().join("k8s");
    let backup = root.join("hermes-hermes-backups/2026-11-01/work");
    std::fs::create_dir_all(&backup).unwrap();
    std::fs::create_dir_all(root.join("charts")).unwrap();
    // Charts are kept available (on the node), wherever they are.
    std::fs::write(backup.join("Copied Song.kf"), b"title: copied").unwrap();
    std::fs::write(root.join("charts/Real Song.kf"), b"title: real").unwrap();
    let before = snapshot(&root);

    let loc = a.add_location("k8s", &root).unwrap();
    a.index_location(&loc).await.unwrap();
    a.make_available().await;
    assert_eq!(projects::available(&a.space, &loc.id).len(), 2);
    assert_eq!(found(&a, "Copied").await, 1);

    let c = a
        .set_location_ignores("k8s", &["/hermes-hermes-backups/".into()], true)
        .unwrap();
    assert_eq!(c.changed, ["/hermes-hermes-backups/"]);
    let again = a
        .set_location_ignores(&loc.id, &["/hermes-hermes-backups/".into()], true)
        .unwrap();
    assert!(again.changed.is_empty(), "already ignored");
    assert_eq!(
        space::ignores(&a.space, &loc.id),
        ["/hermes-hermes-backups/"]
    );

    let st = a.index_location(&loc).await.unwrap();
    assert_eq!((st.files, st.dirs), (1, 1));
    assert!(
        a.index_entry(&loc.id, "hermes-hermes-backups")
            .await
            .is_none(),
        "gone from the index"
    );
    assert!(
        a.index_entry(&loc.id, "charts/Real Song.kf")
            .await
            .is_some()
    );
    assert_eq!(found(&a, "Copied").await, 0, "and from the node's search");
    a.make_available().await;
    let kept = projects::available(&a.space, &loc.id);
    assert_eq!(kept.keys().collect::<Vec<_>>(), ["charts/Real Song.kf"]);

    // Taken back: everything is there again.
    a.set_location_ignores("k8s", &["/hermes-hermes-backups/".into()], false)
        .unwrap();
    assert!(space::ignores(&a.space, &loc.id).is_empty());
    let st = a.index_location(&loc).await.unwrap();
    assert_eq!(st.files, 2);
    assert_eq!(found(&a, "Copied").await, 1);
    a.make_available().await;
    assert_eq!(projects::available(&a.space, &loc.id).len(), 2);

    assert_eq!(snapshot(&root), before, "no file was touched");
    assert!(
        a.set_location_ignores("nowhere", &["x/".into()], true)
            .is_err()
    );
}
