use super::*;

use drive_files::conflicts::{Content, Saver, save};
use drive_files::{files_doc, space, tree};
use loro::ExportMode;
use tokio::sync::mpsc;

use crate::store::Store;

async fn node() -> (Rooms, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("drive.db")).await.unwrap();
    let rooms = Rooms::new(store, crate::auth::Auth::new(None));
    rooms
        .edit(&drive_files::space_doc("home"), "t", |d| {
            for (id, name) in [("pc", "Studio PC"), ("lap", "Laptop")] {
                let device = space::Device {
                    id: id.into(),
                    name: name.into(),
                    kind: "computer".into(),
                    os: "linux".into(),
                    roles: Vec::new(),
                    approved_by: String::new(),
                    added: 1,
                };
                space::add_device(d, &device).unwrap();
            }
        })
        .await
        .unwrap();
    (rooms, dir)
}

/// The tree as one computer has it.
async fn computer(rooms: &Rooms) -> LoroDoc {
    let all = rooms
        .read(&files_doc("home"), |d| {
            d.export(ExportMode::Snapshot).unwrap()
        })
        .await;
    let doc = LoroDoc::new();
    doc.import(&all).unwrap();
    doc
}

/// What that computer changed reaches the node.
async fn send(rooms: &Rooms, doc: &LoroDoc) {
    doc.commit();
    let bytes = doc.export(ExportMode::all_updates()).unwrap();
    let (out, _keep) = mpsc::unbounded_channel();
    let id = files_doc("home");
    rooms.sync.update(7, Some(&out), &id, &bytes).await;
}

async fn paths(rooms: &Rooms) -> Vec<(String, String)> {
    let mut all: Vec<(String, String)> = rooms
        .read(&files_doc("home"), tree::files)
        .await
        .into_iter()
        .map(|(p, e)| (p, e.hash))
        .collect();
    all.sort();
    all
}

/// Two computers offline save the same file: whichever arrives last, both
/// versions are in the tree afterwards, and the second is named after the
/// computer that made it.
#[tokio::test]
async fn both_of_two_saves_made_apart_are_kept() {
    let (rooms, _dir) = node().await;
    let id = rooms
        .edit(&files_doc("home"), "t", |d| {
            let songs = tree::mkdir(d, None, "Songs").unwrap();
            let f = tree::create_file(d, Some(songs), "mix.rpp").unwrap();
            tree::set_content(d, f, 1, "v1").unwrap();
            f
        })
        .await
        .unwrap();
    let mut seen = Seen::default();
    assert!(pass(&rooms, &mut seen).await);
    assert!(!pass(&rooms, &mut seen).await, "nothing changed since");

    let names = rooms
        .read(&drive_files::space_doc("home"), conflicts::device_names)
        .await;
    let (pc, lap) = (computer(&rooms).await, computer(&rooms).await);
    for (doc, device, hash) in [(&pc, "pc", "from pc"), (&lap, "lap", "from lap")] {
        let by = Saver {
            device,
            names: &names,
        };
        let c = Content { hash, size: 2 };
        assert!(save(doc, id, c, Some("v1"), by).unwrap().is_empty());
    }
    send(&rooms, &pc).await;
    pass(&rooms, &mut seen).await;
    assert_eq!(paths(&rooms).await.len(), 1, "one save displaces nothing");
    send(&rooms, &lap).await;
    pass(&rooms, &mut seen).await;

    let all = paths(&rooms).await;
    assert_eq!(all.len(), 2, "{all:?}");
    let (copy, main) = (&all[0], &all[1]);
    assert_eq!(main.0, "Songs/mix.rpp");
    let of = conflicts::parse(copy.0.rsplit('/').next().unwrap()).unwrap();
    assert_eq!(of.of, "mix.rpp");
    let device = if copy.1 == "from pc" {
        "Studio PC"
    } else {
        "Laptop"
    };
    assert_eq!(of.device, device);
    let mut both = [copy.1.as_str(), main.1.as_str()];
    both.sort_unstable();
    assert_eq!(both, ["from lap", "from pc"]);

    // Its own change is looked at once more, and that is all.
    pass(&rooms, &mut seen).await;
    assert!(!pass(&rooms, &mut seen).await);
    assert_eq!(paths(&rooms).await, all);
    // Nor does a node that lost its notes do it again.
    pass(&rooms, &mut Seen::default()).await;
    assert_eq!(paths(&rooms).await, all);
}

/// A take saved on the laptop, offline, in a folder the studio computer
/// threw away: it is back where it was made.
#[tokio::test]
async fn a_file_made_in_a_folder_thrown_away_elsewhere_comes_back() {
    let (rooms, _dir) = node().await;
    let song = rooms
        .edit(&files_doc("home"), "t", |d| {
            let songs = tree::mkdir(d, None, "Songs").unwrap();
            let song = tree::mkdir(d, Some(songs), "Song A").unwrap();
            let f = tree::create_file(d, Some(song), "one.wav").unwrap();
            tree::set_content(d, f, 1, "one").unwrap();
            song
        })
        .await
        .unwrap();
    let mut seen = Seen::default();
    pass(&rooms, &mut seen).await;
    let (pc, lap) = (computer(&rooms).await, computer(&rooms).await);
    tree::trash(&pc, song).unwrap();
    let two = tree::create_file(&lap, Some(song), "two.wav").unwrap();
    tree::set_content(&lap, two, 1, "two").unwrap();

    send(&rooms, &lap).await;
    pass(&rooms, &mut seen).await;
    send(&rooms, &pc).await;
    pass(&rooms, &mut seen).await;
    let all: Vec<String> = paths(&rooms).await.into_iter().map(|(p, _)| p).collect();
    assert_eq!(all, ["Songs/Song A/two.wav", "Trash/Song A/one.wav"]);
}

/// The node stops after the change arrived and before it looked: it looks
/// when it runs again.
#[tokio::test]
async fn what_arrived_just_before_a_stop_is_looked_at_after_it() {
    let (rooms, dir) = node().await;
    let path = dir.path().join("keeper-state.json");
    let mut seen = Seen::default();
    rooms
        .edit(&files_doc("home"), "t", |d| {
            tree::mkdir(d, None, "Songs").unwrap();
        })
        .await
        .unwrap();
    pass(&rooms, &mut seen).await;
    super::save(&path, &seen);
    let again: Seen = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(again.0, seen.0);
    let now = rooms.sync.versions(&files_doc("")).await;
    let decoded = VersionVector::decode(&again.0["home/drive:files"]).unwrap();
    assert_eq!(decoded, now[0].1);
}
