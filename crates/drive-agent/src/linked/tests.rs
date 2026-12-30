//! What share links show, and that a kept link's files are on the node
//! while the link works, and no longer.

use drive_files::projects::{Grant, Level};

use super::*;
use crate::adopt::tests::{device, node, snapshot};

const LINK: &str = "11111111-1111-4111-8111-111111111111";
const OTHER: &str = "22222222-2222-4222-8222-222222222222";

fn until(expires: i64) -> Grant {
    Grant {
        level: Level::View,
        person: String::new(),
        expires,
        download: true,
    }
}

#[test]
fn a_links_files_are_those_its_page_shows() {
    let d = LoroDoc::new();
    let kinds = Kinds::from(Vec::new());
    let song = projects::add_project(&d, "Song A", "MusicRecording").unwrap();
    projects::add_part(&d, &song, "Mixes", "disk", "Song A/Mixes").unwrap();
    projects::add_part_in(&d, &song, "Stems", "band", "laptop", "Stems").unwrap();
    projects::add_part(&d, &song, "Notes", projects::TREE, "Song A").unwrap();
    let audio = ["audio".to_string()];
    projects::add_share_grant(&d, LINK, &song, &audio, "t", &until(1_000)).unwrap();

    let linked = Linked::at(999, &d, &kinds);
    assert!(linked.shows(&kinds, "disk", "Song A/Mixes/v3.wav"));
    assert!(linked.shows(&kinds, "disk", "Song A/Mixes/click.mid"));
    assert!(!linked.shows(&kinds, "disk", "Song A/Mixes/cover.png"));
    assert!(!linked.shows(&kinds, "disk", "Song A/Takes/v3.wav"));
    assert!(!linked.shows(&kinds, "other", "Song A/Mixes/v3.wav"));
    assert!(linked.shows_some_of("disk") && !linked.shows_some_of("other"));
    // Another org's folder and the Drive tree are not this org's disks.
    assert!(!linked.shows_some_of("laptop") && !linked.shows_some_of(projects::TREE));

    assert!(!linked.keeps(&kinds, "disk", "Song A/Mixes/v3.wav"));
    projects::set_share_keep(&d, LINK, true).unwrap();
    let kept = Linked::at(999, &d, &kinds);
    assert!(kept.keeps(&kinds, "disk", "Song A/Mixes/v3.wav"));
    assert!(!kept.keeps(&kinds, "disk", "Song A/Mixes/cover.png"));
    assert!(!Linked::at(1_000, &d, &kinds).shows_some_of("disk"));
    let doc = LoroDoc::new();
    let link = drive_files::links::Link {
        token: OTHER.into(),
        scope: drive_files::links::Scope::Project,
        project: song,
        keep: true,
        expires: 2000,
        ..Default::default()
    };
    drive_files::links::put(&doc, &link).unwrap();
    let held = |now| {
        Linked::with_links(now, &d, &doc, &kinds).keeps(&kinds, "disk", "Song A/Mixes/v3.wav")
    };
    assert!(held(1000));
    assert!(!held(2000));
    drive_files::links::take_back(&doc, OTHER, 1500).unwrap();
    assert!(!held(1501));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_links_files_are_on_the_node_while_the_link_works() {
    let (url, _node) = node().await;
    let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = device(&url, dir.path(), "studio", "Studio PC").await;
    std::fs::create_dir_all(disk.path().join("Send")).unwrap();
    std::fs::write(disk.path().join("Send/song.wav"), vec![7u8; 20_000]).unwrap();
    std::fs::write(disk.path().join("Send/session.zip"), vec![8u8; 20_000]).unwrap();
    std::fs::write(disk.path().join("take.wav"), vec![9u8; 20_000]).unwrap();
    let before = snapshot(disk.path());
    let loc = a.add_location("Disk", disk.path()).unwrap();
    a.index_location(&loc).await.unwrap();
    let song = projects::add_project(&a.space, "Song A", "MusicRecording").unwrap();
    projects::add_part(&a.space, &song, "Send", &loc.id, "Send").unwrap();
    let on_node = || {
        let mut paths: Vec<String> = projects::available(&a.space, &loc.id).into_keys().collect();
        paths.sort();
        paths
    };

    projects::add_share(&a.space, LINK, &song, &[], "t").unwrap();
    a.make_available().await;
    assert!(on_node().is_empty(), "a link alone keeps nothing");

    projects::set_share_keep(&a.space, LINK, true).unwrap();
    assert_eq!(a.make_available().await, 2);
    assert_eq!(on_node(), ["Send/session.zip", "Send/song.wav"]);
    let kept = projects::available_one(&a.space, &loc.id, "Send/song.wav").unwrap();
    let got = reqwest::get(format!("{url}/blobs/{}", kept.hash))
        .await
        .unwrap();
    assert_eq!(got.bytes().await.unwrap(), vec![7u8; 20_000]);

    // Taken back: no longer.
    projects::remove_share(&a.space, LINK).unwrap();
    a.make_available().await;
    assert!(on_node().is_empty());

    // One that runs out: no longer either.
    let later = drive_files::now_ms() + 3_600_000;
    projects::add_share_grant(&a.space, OTHER, &song, &[], "t", &until(later)).unwrap();
    projects::set_share_keep(&a.space, OTHER, true).unwrap();
    a.make_available().await;
    assert_eq!(on_node().len(), 2);
    projects::add_share_grant(&a.space, OTHER, &song, &[], "t", &until(1)).unwrap();
    a.make_available().await;
    assert!(on_node().is_empty());
    assert_eq!(snapshot(disk.path()), before, "a file on disk was touched");
}
