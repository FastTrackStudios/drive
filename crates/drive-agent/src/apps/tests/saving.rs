//! Saving from an app (drive#271): into the Drive's tree, into a folder
//! that is on this disk, and what is left alone.

use std::path::PathBuf;

use drive_local::proto::can;
use drive_local::{Client, SaveAs, SaveState, Saved};

use super::*;

/// Blocking client work beside the async world.
pub(super) async fn app<T: Send + 'static>(
    d: &Dev,
    f: impl FnOnce(Client) -> T + Send + 'static,
) -> T {
    let dir = d.dir.path().to_path_buf();
    tokio::task::spawn_blocking(move || f(Client::connect_in(&dir, "studio").unwrap()))
        .await
        .unwrap()
}

/// An app's own file with `bytes`, and what it asks to save it.
fn written(target: &str, bytes: &[u8], base: Option<&str>) -> (tempfile::TempDir, SaveAs) {
    let dir = tempfile::tempdir().unwrap();
    let from = dir.path().join("export.wav");
    std::fs::write(&from, bytes).unwrap();
    let ask = SaveAs {
        target: target.into(),
        from,
        base: base.map(String::from),
        take: false,
    };
    (dir, ask)
}

pub(super) async fn save(
    d: &Dev,
    target: &str,
    bytes: &[u8],
    base: Option<&str>,
) -> Result<Saved, String> {
    let (_dir, ask) = written(target, bytes, base);
    d.apps.save(&ask).await
}

fn hash_of(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// The tree's version of a file ("" when there is none).
fn in_tree(a: &Agent, path: &str) -> String {
    tree::resolve(&a.files, path)
        .flatten()
        .map(|e| e.hash)
        .unwrap_or_default()
}

/// Whether the working copies were asked to sync since the last look.
async fn sync_asked(a: &Agent) -> bool {
    tokio::time::timeout(Duration::from_millis(50), a.reconcile_soon.notified())
        .await
        .is_ok()
}

/// Voyager's folder with `mix.wav` ("first mix"), shown at Studio/Songs.
pub(super) async fn adopted_songs(w: &World) -> PathBuf {
    let folder = w.v.disk.path().join("Songs");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("mix.wav"), b"first mix").unwrap();
    w.v.a.adopt(&folder, "Studio/Songs").await.unwrap();
    folder
}

pub(super) const MIX: &str = "drive:Studio/Songs/mix.wav";

#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_is_saved_and_then_saved_over() {
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    let a = w.b.a.clone();
    let last = app(&w.b, move |c| {
        assert!(c.can(can::SAVE) && c.can(can::STATE));
        let one = pattern(200_000, 1);
        let (_dir, ask) = written("drive:Songs/A song/mix.wav", &one, None);
        let first = c.save(ask.clone()).unwrap();
        assert_eq!((first.hash.clone(), first.size), (hash_of(&one), 200_000));
        assert_eq!(first.drive_path, "Songs/A song/mix.wav");
        assert_eq!(first.conflict, None);
        assert_eq!(first.state, SaveState::Sending);
        let kept = first.path.as_ref().expect("on this disk");
        assert_eq!(std::fs::read(kept).unwrap(), one);
        assert!(ask.from.exists(), "the app's file stays the app's");
        assert_eq!(in_tree(&a, "Songs/A song/mix.wav"), first.hash);
        assert!(a.pending.has(&first.hash), "queued for the node");

        // Over it, named by its id.
        let target = format!("file:{}", first.id.as_ref().expect("a tree file"));
        let (_dir, ask) = written(&target, b"second", Some(&first.hash));
        let second = c.save(ask.clone()).unwrap();
        assert_eq!(second.id, first.id);
        assert_eq!(second.drive_path, first.drive_path);
        assert_eq!(second.conflict, None);
        assert_eq!(in_tree(&a, "Songs/A song/mix.wav"), hash_of(b"second"));
        let f = c.open(&target).unwrap();
        assert_eq!(std::fs::read(f.path).unwrap(), b"second");

        // The same bytes again are no new version.
        let at = a.fp_anchor();
        assert_eq!(c.save(ask).unwrap(), second);
        assert_eq!(a.fp_anchor(), at);

        // An app that has no more use for its file.
        let (_dir, mut ask) = written(&target, b"third", Some(&second.hash));
        ask.take = true;
        let from = ask.from.clone();
        let third = c.save(ask).unwrap();
        assert!(!from.exists());
        third
    })
    .await;

    // What was kept here reaches the Drive, and the other computer.
    w.b.a.drain_pending(true).await;
    let (va, h) = (w.v.a.clone(), last.hash);
    wait_until("Voyager sees the last version", move || {
        in_tree(&va, "Songs/A song/mix.wav") == h
    })
    .await;
    let f =
        w.v.apps
            .open_for(
                1,
                "drive:Songs/A song/mix.wav",
                &OpenOptions::new(),
                "open",
                &nothing,
            )
            .await
            .unwrap();
    assert_eq!(std::fs::read(f.path).unwrap(), b"third");
}

/// Saves sent without waiting for an answer go in the order they were
/// sent, however long each takes: the last one is what is there.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn quick_saves_of_one_file_end_with_the_last_one() {
    use std::io::{BufRead, Write};
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    let sock = w.b.dir.path().join(drive_local::SOCKET);
    let last = tokio::task::spawn_blocking(move || {
        let s = std::os::unix::net::UnixStream::connect(sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut to = s.try_clone().unwrap();
        let mut answers = std::io::BufReader::new(s).lines();
        writeln!(to, r#"{{"id":1,"op":"hello","app":"studio"}}"#).unwrap();
        answers.next().unwrap().unwrap();
        // The first is the longest to save.
        let files: Vec<_> = (2..=6u8)
            .map(|id| {
                let bytes = pattern(6_000_000 / usize::from(id), id);
                (
                    id,
                    hash_of(&bytes),
                    written("drive:Songs/mix.wav", &bytes, None),
                )
            })
            .collect();
        let mut asks = String::new();
        for (id, _, (_dir, ask)) in &files {
            let from = &ask.from;
            let line = serde_json::json!({
                "id": id, "op": "save", "target": ask.target, "from": from,
            });
            asks.push_str(&format!("{line}\n"));
        }
        to.write_all(asks.as_bytes()).unwrap();
        for (id, hash, _) in &files {
            let line = answers.next().unwrap().unwrap();
            let a: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(a["id"], *id, "{line}");
            assert_eq!(a["ok"]["hash"], hash.as_str(), "{line}");
            assert!(a["ok"]["conflict"].is_null(), "{line}");
        }
        files.last().unwrap().1.clone()
    })
    .await
    .unwrap();
    assert_eq!(in_tree(&w.b.a, "Songs/mix.wav"), last);
    let songs = tree::resolve(&w.b.a.files, "Songs").flatten().unwrap();
    assert_eq!(tree::children(&w.b.a.files, Some(songs.id)).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_over_a_version_the_app_has_not_seen_keeps_both() {
    let w = world().await;
    let mix = "drive:Songs/mix.wav";
    let first = save(&w.b, mix, b"one", None).await.unwrap();
    let theirs = save(&w.b, mix, b"two", Some(&first.hash)).await.unwrap();
    assert_eq!((theirs.id.clone(), theirs.conflict), (first.id, None));

    // An app that opened the first one, and does not know of the second.
    let mine = save(&w.b, mix, b"three", Some(&first.hash)).await.unwrap();
    let name = mine.conflict.expect("put beside it");
    assert!(
        name.starts_with("mix (conflict Battleship ") && name.ends_with(").wav"),
        "{name}"
    );
    assert_eq!(mine.drive_path, format!("Songs/{name}"));
    assert_ne!(mine.id, theirs.id);
    assert_eq!(in_tree(&w.b.a, "Songs/mix.wav"), theirs.hash);
    assert_eq!(in_tree(&w.b.a, &mine.drive_path), hash_of(b"three"));

    // Again on the same day: a name of its own, over neither.
    let more = save(&w.b, mix, b"four", Some(&first.hash)).await.unwrap();
    assert_ne!(more.conflict, Some(name));
    assert_eq!(in_tree(&w.b.a, &mine.drive_path), hash_of(b"three"));
    // The bytes that are there already are no conflict.
    let same = save(&w.b, mix, b"two", Some(&first.hash)).await.unwrap();
    assert_eq!((same.id, same.conflict), (theirs.id, None));
}

#[tokio::test(flavor = "multi_thread")]
async fn what_an_app_may_not_save_to_is_refused_and_left_alone() {
    let w = world().await;
    let files = &w.v.a.files;
    let songs = tree::mkdir(files, None, "Songs").unwrap();
    tree::create_page(files, Some(songs), "notes.md", "page-1").unwrap();
    let old = tree::create_file(files, Some(songs), "old.wav").unwrap();
    tree::trash(files, old).unwrap();
    w.v.a.commit_files();
    let disk = snapshot(w.v.disk.path());
    let at = w.v.a.fp_anchor();

    let own_file = w.v.disk.path().join("notes.txt").display().to_string();
    let trashed = format!("file:{}", tree::id_string(old));
    for (target, why) in [
        ("Scratch:Kits/kick.wav", "a place in the Drive"),
        (own_file.as_str(), "a place in the Drive"),
        ("drive:Songs", "is a folder"),
        ("drive:Songs/", "is a folder"),
        ("drive:", "not the top"),
        ("drive:Trash/old.wav", "Drive's own"),
        ("drive:Songs/../mix.wav", "no `.` or `..`"),
        (trashed.as_str(), "is in the Trash"),
        ("drive:Songs/notes.md", "is a page"),
        ("drive:Songs/notes.md/mix.wav", "is a file, not a folder"),
        ("file:nonsense", "is not a tree id"),
    ] {
        let e = save(&w.v, target, b"new", None).await.unwrap_err();
        assert!(e.contains(why), "{target}: {e}");
    }
    // Nor from anywhere: a file that is not there, one named halfway, the
    // agent's own.
    for (from, why) in [
        (w.v.disk.path().join("nope.wav"), "nope.wav"),
        ("mix.wav".into(), "whole path"),
        (w.v.disk.path().join("Kits"), "is not a file"),
        (w.v.dir.path().join("config.json"), "Drive's own"),
    ] {
        let ask = SaveAs {
            target: "drive:Songs/mix.wav".into(),
            from,
            ..Default::default()
        };
        let e = w.v.apps.save(&ask).await.unwrap_err();
        assert!(e.contains(why), "{e}");
    }
    assert_eq!(snapshot(w.v.disk.path()), disk);
    assert_eq!(w.v.a.fp_anchor(), at);
    assert!(w.v.a.pending.list().is_empty(), "nothing queued");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_in_a_folder_on_this_disk_changes_the_real_file() {
    let w = world().await;
    let a = &w.v.a;
    let folder = adopted_songs(&w).await;
    let (copy, done) = a.own("Studio/Songs").await.unwrap();
    assert_eq!(done.errors, Vec::<String>::new());
    let real = folder.join("mix.wav");
    let first = hash_of(b"first mix");
    assert_eq!(in_tree(a, "Studio/Songs/mix.wav"), first);
    sync_asked(a).await;

    let saved = save(&w.v, MIX, b"second mix", Some(&first)).await.unwrap();
    assert_eq!(std::fs::read(&real).unwrap(), b"second mix");
    assert_eq!(
        std::fs::canonicalize(saved.path.unwrap()).unwrap(),
        std::fs::canonicalize(&real).unwrap()
    );
    assert_eq!((saved.conflict, saved.state), (None, SaveState::Sending));
    assert!(saved.id.is_some());
    assert_eq!(
        std::fs::read(folder.join(".drive-trash/mix.wav")).unwrap(),
        b"first mix",
        "the earlier one is kept"
    );
    assert!(!a.is_cached(&saved.hash), "no second copy of it");
    // The Drive follows with the folder's next sync, asked for at once.
    assert!(sync_asked(a).await);
    let done = a.reconcile(&copy).await.unwrap();
    assert_eq!(done.errors, Vec::<String>::new());
    assert_eq!(in_tree(a, "Studio/Songs/mix.wav"), saved.hash);
    let now = w.v.apps.save_status(MIX).unwrap();
    assert_eq!(now.state, SaveState::OnDrive { computers: 1 });

    // A new one, in a folder that is new too: its id comes with the sync.
    let new = save(&w.v, "drive:Studio/Songs/Bounces/a.wav", b"bounce", None)
        .await
        .unwrap();
    assert_eq!(new.id, None);
    assert_eq!(
        std::fs::read(folder.join("Bounces/a.wav")).unwrap(),
        b"bounce"
    );
    a.reconcile(&copy).await.unwrap();
    assert_eq!(in_tree(a, "Studio/Songs/Bounces/a.wav"), new.hash);

    // Changed on the disk by another program since the app opened it.
    std::fs::write(&real, b"another program's mix").unwrap();
    let mine = save(&w.v, MIX, b"third mix", Some(&saved.hash))
        .await
        .unwrap();
    let name = mine.conflict.expect("put beside it");
    assert_eq!(std::fs::read(&real).unwrap(), b"another program's mix");
    assert_eq!(std::fs::read(folder.join(&name)).unwrap(), b"third mix");
    a.reconcile(&copy).await.unwrap();
    assert_eq!(
        in_tree(a, "Studio/Songs/mix.wav"),
        hash_of(b"another program's mix")
    );
    assert_eq!(in_tree(a, &format!("Studio/Songs/{name}")), mine.hash);

    let left: Vec<String> = std::fs::read_dir(&folder)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// The other computer saved a version this disk has not got yet, and the
/// app opened that one: the save goes over it, and then onto the disk,
/// with no conflict made of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_over_a_version_not_on_this_disk_yet_goes_over_the_drives() {
    let w = world().await;
    let a = &w.v.a;
    let folder = adopted_songs(&w).await;
    let (copy, _) = a.own("Studio/Songs").await.unwrap();
    let ba = w.b.a.clone();
    wait_until("Battleship sees the song, the Drive's own", move || {
        !in_tree(&ba, "Studio/Songs/mix.wav").is_empty()
            && !drive_files::working::working_copies(&ba.space).is_empty()
    })
    .await;
    let theirs = save(&w.b, MIX, b"their mix", None).await.unwrap();
    let (va, h) = (a.clone(), theirs.hash.clone());
    wait_until("Voyager sees the new version", move || {
        in_tree(&va, "Studio/Songs/mix.wav") == h
    })
    .await;
    sync_asked(a).await;

    let mine = save(&w.v, MIX, b"mine over theirs", Some(&theirs.hash))
        .await
        .unwrap();
    assert_eq!((mine.id, mine.conflict), (theirs.id, None));
    assert_eq!(in_tree(a, "Studio/Songs/mix.wav"), mine.hash);
    assert_eq!(std::fs::read(folder.join("mix.wav")).unwrap(), b"first mix");
    assert!(sync_asked(a).await);
    let done = a.reconcile(&copy).await.unwrap();
    assert_eq!((done.errors, done.conflicts), (Vec::new(), 0));
    assert_eq!(
        std::fs::read(folder.join("mix.wav")).unwrap(),
        b"mine over theirs"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_adopted_folders_file_is_saved_only_where_the_folder_is() {
    let w = world().await;
    let folder = adopted_songs(&w).await;
    let saved = save(&w.v, MIX, b"second mix", Some(&hash_of(b"first mix")))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(folder.join("mix.wav")).unwrap(),
        b"second mix"
    );
    assert_eq!((saved.id, saved.state), (None, SaveState::Here));

    let ba = w.b.a.clone();
    wait_until("Battleship sees the adoption", move || {
        !ba.adoptions().is_empty()
    })
    .await;
    let e = save(&w.b, MIX, b"from afar", None).await.unwrap_err();
    assert!(e.contains("Voyager"), "{e}");
    assert_eq!(in_tree(&w.b.a, "Studio/Songs/mix.wav"), "");
    assert_eq!(
        std::fs::read(folder.join("mix.wav")).unwrap(),
        b"second mix"
    );
}

/// No node at all: saved here all the same, at once.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_with_no_network_is_kept_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let node = format!("ws://127.0.0.1:{}/sync", closed_port());
    let cfg = crate::pending::agent_tests::config(&node);
    let a = Agent::start_with(dir.path(), cfg, "Voyager", dir.path().join("state")).await;
    let a = Arc::new(a);
    let apps = Apps::open(&a).unwrap();
    let (_dir, ask) = written("drive:Songs/mix.wav", b"offline", None);
    let saved = tokio::time::timeout(Duration::from_secs(10), apps.save(&ask))
        .await
        .expect("no wait for a network")
        .unwrap();
    let why = "Drive can't be reached".to_string();
    assert_eq!(saved.state, SaveState::NotSent { why });
    assert_eq!(std::fs::read(saved.path.unwrap()).unwrap(), b"offline");
    assert_eq!(in_tree(&a, "Songs/mix.wav"), saved.hash);
    assert!(a.pending.has(&saved.hash), "sent once there is a node");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_is_kept_in_the_drive_where_it_is() {
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    let folder = w.b.disk.path().join("New song");
    std::fs::create_dir_all(folder.join("Audio")).unwrap();
    std::fs::write(folder.join("song.rpp"), b"a session").unwrap();
    std::fs::write(folder.join("Audio/kick.wav"), pattern(40_000, 5)).unwrap();
    let before = snapshot(&folder);

    let (at, own) = (folder.clone(), w.b.dir.path().to_path_buf());
    app(&w.b, move |c| {
        let kept = c.keep(&at, "Songs/New song").unwrap();
        assert_eq!(kept.drive_path, "Songs/New song");
        assert_eq!(kept.path, std::fs::canonicalize(&at).unwrap());
        assert!(kept.id.is_some());
        // Asked again: it is where it is.
        assert_eq!(c.keep(&at, "Elsewhere").unwrap(), kept);
        for (folder, to, why) in [
            (at.join("song.rpp"), "Songs/B", "is not a folder"),
            (at.join("nope"), "Songs/B", "nope"),
            (own, "Songs/B", "Drive's own files"),
        ] {
            let e = c.keep(&folder, to).unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        }
    })
    .await;

    let a = &w.b.a;
    assert!(sync_asked(a).await);
    let copies = a.my_working_copies();
    assert_eq!(copies.len(), 1);
    let done = a.reconcile(&copies[0]).await.unwrap();
    assert_eq!(done.errors, Vec::<String>::new());
    assert_eq!(in_tree(a, "Songs/New song/song.rpp"), hash_of(b"a session"));
    assert!(!in_tree(a, "Songs/New song/Audio/kick.wav").is_empty());
    assert_eq!(snapshot(&folder), before, "nothing in it is touched");
}
