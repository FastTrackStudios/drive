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

fn blobs(dir: &tempfile::TempDir) -> BlobStore {
    drive_files::storage::StorageConfig::Fs {
        root: dir.path().join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap()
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
    let (rooms, dir) = node().await;
    let store = blobs(&dir);
    let id = rooms
        .edit(&files_doc("home"), "t", |d| {
            let songs = tree::mkdir(d, None, "Songs").unwrap();
            let f = tree::create_file(d, Some(songs), "mix.rpp").unwrap();
            tree::set_content(d, f, 1, "v1").unwrap();
            f
        })
        .await
        .unwrap();
    let mut seen = Notes::default();
    assert!(pass(&rooms, &store, &mut seen, 1).await);
    assert!(
        !pass(&rooms, &store, &mut seen, 1).await,
        "nothing changed since"
    );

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
    pass(&rooms, &store, &mut seen, 1).await;
    assert_eq!(paths(&rooms).await.len(), 1, "one save displaces nothing");
    send(&rooms, &lap).await;
    pass(&rooms, &store, &mut seen, 1).await;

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
    pass(&rooms, &store, &mut seen, 1).await;
    assert!(!pass(&rooms, &store, &mut seen, 1).await);
    assert_eq!(paths(&rooms).await, all);
    // Nor does a node that lost its notes do it again.
    pass(&rooms, &store, &mut Notes::default(), 1).await;
    assert_eq!(paths(&rooms).await, all);
}

/// A take saved on the laptop, offline, in a folder the studio computer
/// threw away: it is back where it was made.
#[tokio::test]
async fn a_file_made_in_a_folder_thrown_away_elsewhere_comes_back() {
    let (rooms, dir) = node().await;
    let store = blobs(&dir);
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
    let mut seen = Notes::default();
    pass(&rooms, &store, &mut seen, 1).await;
    let (pc, lap) = (computer(&rooms).await, computer(&rooms).await);
    tree::trash(&pc, song).unwrap();
    let two = tree::create_file(&lap, Some(song), "two.wav").unwrap();
    tree::set_content(&lap, two, 1, "two").unwrap();

    send(&rooms, &lap).await;
    pass(&rooms, &store, &mut seen, 1).await;
    send(&rooms, &pc).await;
    pass(&rooms, &store, &mut seen, 1).await;
    let all: Vec<String> = paths(&rooms).await.into_iter().map(|(p, _)| p).collect();
    assert_eq!(all, ["Songs/Song A/two.wav", "Trash/Song A/one.wav"]);
}

/// The node stops after the change arrived and before it looked: it looks
/// when it runs again.
#[tokio::test]
async fn what_arrived_just_before_a_stop_is_looked_at_after_it() {
    let (rooms, dir) = node().await;
    let path = dir.path().join("keeper-state.json");
    let mut seen = Notes::default();
    rooms
        .edit(&files_doc("home"), "t", |d| {
            tree::mkdir(d, None, "Songs").unwrap();
        })
        .await
        .unwrap();
    pass(&rooms, &blobs(&dir), &mut seen, 1).await;
    super::save(&path, &seen.seen);
    let again: Seen = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(again.0, seen.seen.0);
    let now = rooms.sync.versions(&files_doc("")).await;
    let decoded = VersionVector::decode(&again.0["home/drive:files"]).unwrap();
    assert_eq!(decoded, now[0].1);
}

/// `Songs/mix.rpp` in the tree, and the names of the computers.
async fn a_mix(rooms: &Rooms) -> (TreeID, std::collections::HashMap<String, String>) {
    let id = rooms
        .edit(&files_doc("home"), "t", |d| {
            let songs = tree::mkdir(d, None, "Songs").unwrap();
            let f = tree::create_file(d, Some(songs), "mix.rpp").unwrap();
            tree::set_content(d, f, 1, "v1").unwrap();
            f
        })
        .await
        .unwrap();
    let registry = drive_files::space_doc("home");
    (id, rooms.read(&registry, conflicts::device_names).await)
}

/// The studio computer notes a save of `first` while it is offline, and the
/// laptop's version, saved meanwhile, is the one the tree goes on with. The
/// studio computer's tree, once the server has both.
async fn a_save_that_lost(
    rooms: &Rooms,
    id: TreeID,
    names: &std::collections::HashMap<String, String>,
    first: &str,
) -> LoroDoc {
    let (pc, lap) = (computer(rooms).await, computer(rooms).await);
    let by = |device| Saver { device, names };
    let content = |hash| Content { hash, size: 2 };
    save(&pc, id, content(first), Some("v1"), by("pc")).unwrap();
    // (More was done on the laptop, so its version is the later one.)
    for n in 0..20 {
        tree::mkdir(&lap, None, &format!("Album {n}")).unwrap();
    }
    save(&lap, id, content("from lap"), Some("v1"), by("lap")).unwrap();
    send(rooms, &lap).await;
    send(rooms, &pc).await;
    let mix = rooms.read(&files_doc("home"), |d| tree::entry(d, id)).await;
    assert_eq!(mix.unwrap().hash, "from lap");
    pc
}

#[tokio::test]
async fn a_save_replaced_before_it_was_sent_leaves_no_empty_copy() {
    let (rooms, dir) = node().await;
    let store = blobs(&dir);
    let (id, names) = a_mix(&rooms).await;
    let mut notes = Notes::default();
    pass(&rooms, &store, &mut notes, 1).await;

    let first = drive_files::hash::of_bytes(b"the first save, never sent");
    let pc = a_save_that_lost(&rooms, id, &names, &first).await;
    assert!(pass(&rooms, &store, &mut notes, 1).await);
    assert_eq!(paths(&rooms).await.len(), 1, "its bytes are nowhere");
    assert!(!pass(&rooms, &store, &mut notes, 2).await, "it only waits");

    // The computer sends what it has by now: made from the first one, over
    // the laptop's.
    let node = rooms
        .read(&files_doc("home"), |d| {
            d.export(ExportMode::Snapshot).unwrap()
        })
        .await;
    pc.import(&node).unwrap();
    let by = Saver {
        device: "pc",
        names: &names,
    };
    let second = Content {
        hash: "second",
        size: 3,
    };
    save(&pc, id, second, Some(&first), by).unwrap();
    send(&rooms, &pc).await;
    for now in [3, WAIT_MS * 2] {
        pass(&rooms, &store, &mut notes, now).await;
        let all = paths(&rooms).await;
        let hashes: Vec<&str> = all.iter().map(|(_, h)| h.as_str()).collect();
        assert_eq!(hashes, ["from lap", "second"], "{all:?}");
    }
    assert!(notes.waiting.0.is_empty());
}

#[tokio::test]
async fn a_save_is_kept_when_its_bytes_arrive_or_when_they_never_do() {
    for arrives in [true, false] {
        let (rooms, dir) = node().await;
        let store = blobs(&dir);
        let (id, names) = a_mix(&rooms).await;
        let mut notes = Notes::default();
        pass(&rooms, &store, &mut notes, 1).await;

        let bytes = b"a long take, still on its way".to_vec();
        let hash = drive_files::hash::of_bytes(&bytes);
        a_save_that_lost(&rooms, id, &names, &hash).await;
        pass(&rooms, &store, &mut notes, 1).await;
        assert_eq!(paths(&rooms).await.len(), 1);
        // The server stops and starts in between.
        let path = dir.path().join("waiting.json");
        super::save(&path, &notes.waiting);
        notes.waiting = super::read(&path);

        let now = if arrives {
            store.put(bytes).await.unwrap();
            2
        } else {
            assert!(!pass(&rooms, &store, &mut notes, WAIT_MS).await);
            WAIT_MS + 1
        };
        assert!(pass(&rooms, &store, &mut notes, now).await);
        let all = paths(&rooms).await;
        assert_eq!(all.len(), 2, "{all:?}");
        assert!(all.iter().any(|(_, h)| *h == hash), "{all:?}");
        assert!(notes.waiting.0.is_empty());
    }
}

/// Two servers have the same pair of saves before they hear of each other's
/// copy: one copy is left, the same one on both, and the other's content is
/// in the Trash.
#[tokio::test]
async fn two_servers_leave_one_copy() {
    let (one, dir_one) = node().await;
    let (two, dir_two) = node().await;
    let (blobs_one, blobs_two) = (blobs(&dir_one), blobs(&dir_two));
    let (id, names) = a_mix(&one).await;
    send(&two, &computer(&one).await).await;
    let (mut notes_one, mut notes_two) = (Notes::default(), Notes::default());
    pass(&one, &blobs_one, &mut notes_one, 1).await;
    pass(&two, &blobs_two, &mut notes_two, 1).await;

    a_save_that_lost(&one, id, &names, "from pc").await;
    send(&two, &computer(&one).await).await;
    pass(&one, &blobs_one, &mut notes_one, 1).await;
    pass(&two, &blobs_two, &mut notes_two, 1).await;
    let meet = async || {
        send(&two, &computer(&one).await).await;
        send(&one, &computer(&two).await).await;
    };
    meet().await;
    let copies = |all: &[(String, String)]| {
        let of = |(p, h): &(String, String)| p.starts_with("Songs/") && h == "from pc";
        all.iter().filter(|x| of(x)).count()
    };
    assert_eq!(copies(&paths(&one).await), 2, "each made one");
    for _ in 0..3 {
        pass(&one, &blobs_one, &mut notes_one, 1).await;
        pass(&two, &blobs_two, &mut notes_two, 1).await;
        meet().await;
    }
    let all = paths(&one).await;
    assert_eq!(all, paths(&two).await);
    assert_eq!(copies(&all), 1, "{all:?}");
    assert_eq!(all.iter().filter(|(_, h)| h == "from pc").count(), 2);
    assert!(all.contains(&("Songs/mix.rpp".into(), "from lap".into())));
}

/// Two copies that somebody did something with are both theirs.
#[tokio::test]
async fn a_copy_that_was_renamed_or_saved_stays() {
    for renamed in [true, false] {
        let (rooms, dir) = node().await;
        let store = blobs(&dir);
        let (id, names) = a_mix(&rooms).await;
        let other = computer(&rooms).await;
        let mut notes = Notes::default();
        pass(&rooms, &store, &mut notes, 1).await;
        let version = |doc: &LoroDoc, hash| {
            let by = Saver {
                device: "pc",
                names: &names,
            };
            let c = Content { hash, size: 2 };
            save(doc, id, c, Some("older"), by).unwrap()
        };
        // Both put "v1" beside the file.
        let mine = version(&other, "x")[0];
        if renamed {
            let folder = tree::parent_of(&other, mine);
            tree::rename(&other, mine, folder, "mix I like.rpp").unwrap();
        } else {
            tree::set_content(&other, mine, 3, "went on").unwrap();
        }
        let theirs = computer(&rooms).await;
        version(&theirs, "x");
        send(&rooms, &other).await;
        send(&rooms, &theirs).await;
        let before = paths(&rooms).await;
        pass(&rooms, &store, &mut notes, 1).await;
        assert_eq!(paths(&rooms).await, before);
        assert!(before.len() >= 3, "{before:?}");
    }
}
