//! Working copies end to end in one process: a node, the device whose disk
//! has the folder, and a second device that sees the tree.

use std::path::Path;
use std::sync::Arc;

use drive_files::{adopt, standing, tree, working};

use crate::adopt::tests::{device, node, snapshot, songs, wait_until};
use crate::agent::{Agent, State};

/// The file at `rel` in `a`'s tree: its hash ("" if none).
fn tree_hash(a: &Agent, rel: &str) -> String {
    match tree::resolve(&a.files, rel) {
        Some(Some(e)) if !e.dir => e.hash,
        _ => String::new(),
    }
}

fn report(a: &Agent, w: &working::WorkingCopy) -> String {
    let folder = a.working_folder(w).unwrap();
    super::status::line(&a.dir, w, &folder, &a.pending.list(), false)
}

fn read(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap()
}

/// Two devices; `studio` has a song folder adopted at Studio/Songs and
/// owns it.
async fn owned() -> (
    Arc<Agent>,
    Arc<Agent>,
    std::path::PathBuf,
    Vec<tempfile::TempDir>,
) {
    let (url, node_dir) = node().await;
    let (da, db, disk) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let a = device(&url, da.path(), "studio", "Studio PC").await;
    let b = device(&url, db.path(), "laptop", "Laptop").await;
    let folder = songs(disk.path());
    a.adopt(&folder, "Studio/Songs").await.unwrap();
    (a, b, folder, vec![node_dir, da, db, disk])
}

#[tokio::test(flavor = "multi_thread")]
async fn owning_an_adoption_puts_its_files_in_the_tree_and_leaves_the_disk_alone() {
    let (a, b, folder, _keep) = owned().await;
    let before = snapshot(&folder);

    let (w, done) = a.own("Studio/Songs").await.unwrap();
    assert_eq!(done.up, 3, "{done:?}");
    assert!(done.errors.is_empty(), "{:?}", done.errors);
    assert_eq!(snapshot(&folder), before, "owning touches no file on disk");

    // The adoption is gone; the tree has the files, with their bytes.
    assert!(adopt::adoptions(&a.space).is_empty());
    assert_eq!(working::working_copies(&a.space), vec![w.clone()]);
    let kick = tree_hash(&a, "Studio/Songs/Song A/Audio/kick.wav");
    assert_eq!(
        kick,
        drive_files::hash::of_bytes(&read(&folder.join("Song A/Audio/kick.wav")))
    );

    // Another device sees ordinary files and can read them.
    wait_until("the laptop sees the tree", || {
        !tree_hash(&b, "Studio/Songs/Song B/notes.txt").is_empty()
    })
    .await;
    let h = tree_hash(&b, "Studio/Songs/Song B/notes.txt");
    assert_eq!(b.fetch_bytes(&h).await.unwrap(), b"bridge twice");

    // The mount here still shows the folder in place.
    assert!(matches!(
        a.spot("Studio/Songs/Song A"),
        Some(crate::adopt::Spot::Here { .. })
    ));
    assert!(b.spot("Studio/Songs/Song A").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_here_on_the_device_that_has_it_as_a_plain_file() {
    let (a, b, folder, _keep) = owned().await;
    a.own("Studio/Songs").await.unwrap();
    let notes = "Studio/Songs/Song B/notes.txt";
    wait_until("the laptop sees the tree", || {
        !tree_hash(&b, notes).is_empty()
    })
    .await;
    let state = |a: &Agent| a.state(&tree::resolve(&a.files, notes).unwrap().unwrap());
    assert_eq!(state(&a).as_str(), "here");
    assert_ne!(state(&b), State::InPlace, "the laptop only sees it");

    // Not once it is gone from the disk.
    std::fs::remove_file(folder.join("Song B/notes.txt")).unwrap();
    assert_ne!(state(&a), State::InPlace);
}

#[tokio::test(flavor = "multi_thread")]
async fn edits_on_either_side_reach_the_other() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();

    // Here: an edit and a new file go to the tree.
    std::fs::write(folder.join("Song B/notes.txt"), b"bridge three times").unwrap();
    std::fs::write(folder.join("Song B/lyrics.txt"), b"la la").unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.up, 2, "{done:?}");
    wait_until("the laptop sees the edit", || {
        tree_hash(&b, "Studio/Songs/Song B/notes.txt")
            == drive_files::hash::of_bytes(b"bridge three times")
    })
    .await;

    // Elsewhere: an edit made on the laptop comes down to the disk.
    let notes = tree::resolve(&b.files, "Studio/Songs/Song B")
        .unwrap()
        .unwrap();
    let src = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(src.path(), b"from the laptop").unwrap();
    b.put(src.path(), Some(notes.id), "notes.txt")
        .await
        .unwrap();
    wait_until("the studio sees the laptop's edit", || {
        tree_hash(&a, "Studio/Songs/Song B/notes.txt")
            == drive_files::hash::of_bytes(b"from the laptop")
    })
    .await;
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.down, 1, "{done:?}");
    assert_eq!(read(&folder.join("Song B/notes.txt")), b"from the laptop");

    // Nothing more to do once level.
    assert_eq!(
        a.reconcile(&w).await.unwrap(),
        crate::working::Reconciled::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deletes_go_to_the_other_sides_trash_and_renames_follow() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();

    // Deleted here: to the Drive's Trash.
    std::fs::remove_file(folder.join("Song B/notes.txt")).unwrap();
    a.reconcile(&w).await.unwrap();
    assert!(tree::resolve(&a.files, "Studio/Songs/Song B/notes.txt").is_none());

    // Renamed here: the same tree file, renamed (not trashed and made anew).
    let id_before = tree::resolve(&a.files, "Studio/Songs/Song A/Song A.rpp")
        .unwrap()
        .unwrap()
        .id;
    std::fs::rename(
        folder.join("Song A/Song A.rpp"),
        folder.join("Song A/Song A v2.rpp"),
    )
    .unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.trashed, 0, "{done:?}");
    let renamed = tree::resolve(&a.files, "Studio/Songs/Song A/Song A v2.rpp")
        .unwrap()
        .unwrap();
    assert_eq!(renamed.id, id_before);

    // Renamed in the Drive (on the laptop): renamed on disk.
    wait_until("the laptop sees the rename", || {
        tree::resolve(&b.files, "Studio/Songs/Song A/Song A v2.rpp").is_some()
    })
    .await;
    let e = tree::resolve(&b.files, "Studio/Songs/Song A/Audio/kick.wav")
        .unwrap()
        .unwrap();
    let audio = tree::parent_of(&b.files, e.id);
    tree::rename(&b.files, e.id, audio, "kick-in.wav").unwrap();
    b.commit_files();
    wait_until("the studio sees it", || {
        tree::resolve(&a.files, "Studio/Songs/Song A/Audio/kick-in.wav").is_some()
    })
    .await;
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.moved, 1, "{done:?}");
    assert!(folder.join("Song A/Audio/kick-in.wav").exists());
    assert!(!folder.join("Song A/Audio/kick.wav").exists());

    // Removed in the Drive: into the folder's .drive-trash, not deleted.
    let e = tree::resolve(&b.files, "Studio/Songs/Song A/Song A v2.rpp")
        .unwrap()
        .unwrap();
    tree::trash(&b.files, e.id).unwrap();
    b.commit_files();
    wait_until("the studio sees it", || {
        tree::resolve(&a.files, "Studio/Songs/Song A/Song A v2.rpp").is_none()
    })
    .await;
    a.reconcile(&w).await.unwrap();
    assert!(!folder.join("Song A/Song A v2.rpp").exists());
    assert!(folder.join(".drive-trash/Song A/Song A v2.rpp").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_on_both_sides_keeps_both() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    wait_until("the laptop sees the tree", || {
        !tree_hash(&b, "Studio/Songs/Song B/notes.txt").is_empty()
    })
    .await;

    let song_b = tree::resolve(&b.files, "Studio/Songs/Song B")
        .unwrap()
        .unwrap();
    let src = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(src.path(), b"laptop version").unwrap();
    b.put(src.path(), Some(song_b.id), "notes.txt")
        .await
        .unwrap();
    wait_until("the studio sees it", || {
        tree_hash(&a, "Studio/Songs/Song B/notes.txt")
            == drive_files::hash::of_bytes(b"laptop version")
    })
    .await;
    std::fs::write(folder.join("Song B/notes.txt"), b"studio version, longer").unwrap();

    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.conflicts, 1, "{done:?}");
    assert!(report(&a, &w).contains("1 file changed on two computers"));
    // The program here may still have the file open: it keeps the name.
    let notes = folder.join("Song B/notes.txt");
    assert_eq!(read(&notes), b"studio version, longer");
    let aside = conflicts_in(&folder.join("Song B"));
    assert_eq!(aside.len(), 1, "{aside:?}");
    assert!(aside[0].contains("(conflict Laptop"), "{aside:?}");
    let theirs = folder.join("Song B").join(&aside[0]);
    assert_eq!(read(&theirs), b"laptop version");
    assert!(!tree_hash(&a, &format!("Studio/Songs/Song B/{}", aside[0])).is_empty());
    let level = a.reconcile(&w).await.unwrap();
    assert_eq!(level, crate::working::Reconciled::default());

    // And it saves again, without having seen the other one.
    std::fs::write(&notes, b"studio version, longer still").unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.up, done.conflicts), (1, 0), "{done:?}");
    assert_eq!(read(&theirs), b"laptop version");
}

/// The names of the conflict copies in a folder.
fn conflicts_in(dir: &Path) -> Vec<String> {
    let mut names = names(dir);
    names.retain(|n| n.contains("(conflict "));
    names
}

/// A version from another computer comes down while a program has the file
/// open, and the program saves over it without having seen it: that version
/// is still to be found.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_saved_over_by_a_program_that_never_saw_it_is_in_the_trash() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    put(&b, "Studio/Songs/Song B", "notes.txt", b"laptop version").await;
    in_tree(&a, "Studio/Songs/Song B/notes.txt", b"laptop version").await;
    assert_eq!(a.reconcile(&w).await.unwrap().down, 1);
    let notes = folder.join("Song B/notes.txt");
    for text in ["from the program, one", "from the program, two!"] {
        std::fs::write(&notes, text).unwrap();
        assert_eq!(a.reconcile(&w).await.unwrap().up, 1);
    }
    let bin = tree::resolve(&a.files, "Trash").flatten().unwrap();
    let kept: Vec<String> = tree::children(&a.files, Some(bin.id))
        .into_iter()
        .map(|e| e.hash)
        .collect();
    let theirs = drive_files::hash::of_bytes(b"laptop version");
    assert_eq!(kept, [theirs], "that one, and once");
}

#[tokio::test(flavor = "multi_thread")]
async fn owning_is_refused_off_the_device_that_has_the_folder() {
    let (_a, b, _folder, _keep) = owned().await;
    wait_until("the laptop sees the adoption", || {
        !adopt::adoptions(&b.space).is_empty()
    })
    .await;
    let e = b.own("Studio/Songs").await.unwrap_err();
    assert!(e.contains("run `drive own` there"), "{e}");
    assert!(e.contains("Studio PC"), "{e}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pass_that_would_trash_many_files_is_refused() {
    let (a, _b, folder, _keep) = owned().await;
    for i in 0..30 {
        std::fs::write(
            folder.join(format!("Song B/take-{i:02}.wav")),
            format!("take {i}"),
        )
        .unwrap();
    }
    let (w, done) = a.own("Studio/Songs").await.unwrap();
    assert_eq!(done.up, 33, "{done:?}");
    // The folder's files all gone at once (a disk unmounted, a bad copy):
    // nothing goes to the Trash, and it says so.
    for i in 0..30 {
        std::fs::remove_file(folder.join(format!("Song B/take-{i:02}.wav"))).unwrap();
    }
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.trashed, 0, "{done:?}");
    assert!(report(&a, &w).contains("30 deletions held back"));
    let said = standing::of(&a.space, &w).unwrap();
    assert_eq!(said.held_back.on_disk.files, 30);
    assert_eq!(said.held_back.on_disk.names[0], "Song B/take-00.wav");
    assert_eq!(said.held_back.in_drive.files, 0);
    assert_eq!(said.error, None, "not said twice");
    assert!(
        done.errors
            .iter()
            .any(|e| e.contains("would go to a trash")),
        "{done:?}"
    );
    assert!(tree::resolve(&a.files, "Studio/Songs/Song B/take-07.wav").is_some());
}

/// Where take `i` is in the folder.
fn take(i: usize) -> String {
    format!("Song B/take-{i:02}.wav")
}

fn record_takes(folder: &Path, takes: std::ops::Range<usize>) {
    for i in takes {
        std::fs::write(folder.join(take(i)), format!("take {i}")).unwrap();
    }
}

fn delete_takes(folder: &Path, takes: std::ops::Range<usize>) {
    for i in takes {
        std::fs::remove_file(folder.join(take(i))).unwrap();
    }
}

/// A person says the files held back may go: that one pass sends them to the
/// Trash, and the next big deletion is held back again.
#[tokio::test(flavor = "multi_thread")]
async fn an_allowance_is_good_for_one_pass() {
    let (a, _b, folder, _keep) = owned().await;
    record_takes(&folder, 0..30);
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let allow = || super::allow_deletes(&a.space, &a.files, "Studio/Songs", "Laptop");
    assert!(allow().unwrap_err().contains("nothing is held back"));

    delete_takes(&folder, 0..30);
    assert_eq!(a.reconcile(&w).await.unwrap().held_back.count(), 30);
    assert!(!a.has_new_answer());
    assert_eq!(allow(), Ok(30));
    assert!(a.has_new_answer());
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.trashed, done.held_back.count()), (30, 0), "{done:?}");
    assert!(!a.has_new_answer());
    assert_eq!(standing::unanswered(&a.space, &w), None);
    assert!(tree::resolve(&a.files, "Studio/Songs/Song B/take-07.wav").is_none());

    record_takes(&folder, 0..30);
    a.reconcile(&w).await.unwrap();
    delete_takes(&folder, 0..30);
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.trashed, done.held_back.count()), (0, 30), "{done:?}");
}

/// More files gone than the person saw: the answer does not count, for this
/// pass or a later one.
#[tokio::test(flavor = "multi_thread")]
async fn an_allowance_does_not_count_for_more_files() {
    let (a, _b, folder, _keep) = owned().await;
    record_takes(&folder, 0..35);
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    delete_takes(&folder, 0..30);
    a.reconcile(&w).await.unwrap();
    working::ask(&a.space, &w, working::Answer::Remove, 30, "Laptop").unwrap();
    delete_takes(&folder, 30..33);
    for _ in 0..2 {
        let done = a.reconcile(&w).await.unwrap();
        assert_eq!((done.trashed, done.held_back.count()), (0, 33), "{done:?}");
    }
}

/// Put back: what was deleted on the disk comes down again, what went from
/// the Drive goes up again, and nothing goes to a trash.
#[tokio::test(flavor = "multi_thread")]
async fn files_held_back_are_put_back_from_the_other_side() {
    let (a, _b, folder, _keep) = owned().await;
    record_takes(&folder, 0..30);
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let put_back = || working::ask(&a.space, &w, working::Answer::PutBack, 30, "Laptop").unwrap();

    delete_takes(&folder, 0..30);
    a.reconcile(&w).await.unwrap();
    assert!(put_back());
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.down, done.trashed), (30, 0), "{done:?}");
    assert_eq!(read(&folder.join(take(7))), b"take 7");
    assert_eq!(a.reconcile(&w).await.unwrap(), super::Reconciled::default());

    for i in 0..30 {
        let e = tree::resolve(&a.files, &format!("Studio/Songs/{}", take(i)));
        tree::trash(&a.files, e.flatten().unwrap().id).unwrap();
    }
    a.commit_files();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.held_back.in_drive.files, 30, "{done:?}");
    assert!(put_back());
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.up, done.trashed), (30, 0), "{done:?}");
    assert!(!tree_hash(&a, &format!("Studio/Songs/{}", take(7))).is_empty());
    assert_eq!(read(&folder.join(take(7))), b"take 7");
    assert_eq!(a.reconcile(&w).await.unwrap(), super::Reconciled::default());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_the_tree_behind_the_last_sync_does_nothing() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let before = snapshot(&folder);
    // The last sync names a file this copy of the tree does not have (it
    // was made by another process whose change has not arrived yet).
    let state = a
        .dir
        .join("working")
        .join(format!("{}.json", w.root.replace(['@', '/'], "_")));
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
    v["Song B/from-elsewhere.txt"] =
        serde_json::json!({ "id": "999@424242", "hash": "x", "size": 1, "mtime": 1 });
    std::fs::write(&state, v.to_string()).unwrap();
    let e = a.reconcile(&w).await.unwrap_err();
    assert!(e.contains("behind the last sync"), "{e}");
    assert!(report(&a, &w).contains("Not synced: "));
    assert_eq!(snapshot(&folder), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_replaced_by_the_drives_version_is_kept_in_the_folders_trash() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    wait_until("the laptop sees the tree", || {
        !tree_hash(&b, "Studio/Songs/Song B/notes.txt").is_empty()
    })
    .await;
    let song_b = tree::resolve(&b.files, "Studio/Songs/Song B")
        .unwrap()
        .unwrap();
    let src = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(src.path(), b"newer, from the laptop").unwrap();
    b.put(src.path(), Some(song_b.id), "notes.txt")
        .await
        .unwrap();
    wait_until("the studio sees it", || {
        tree_hash(&a, "Studio/Songs/Song B/notes.txt")
            == drive_files::hash::of_bytes(b"newer, from the laptop")
    })
    .await;
    assert_eq!(a.reconcile(&w).await.unwrap().down, 1);
    assert_eq!(
        read(&folder.join("Song B/notes.txt")),
        b"newer, from the laptop"
    );
    assert_eq!(
        read(&folder.join(".drive-trash/Song B/notes.txt")),
        b"bridge twice"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_is_a_markdown_file_on_disk_both_ways() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();

    // A page made in the Drive comes down as a plain .md file.
    let p = crate::pages::create(
        &a,
        "Studio/Songs/Song B/Ideas",
        "# Ideas\n\nA key change.\n",
    )
    .await
    .unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.down, 1, "{done:?}");
    assert!(done.errors.is_empty(), "{:?}", done.errors);
    let file = folder.join("Song B/Ideas.md");
    assert_eq!(read(&file), b"# Ideas\n\nA key change.\n");

    // Saved in an editor (Obsidian) while someone typed into the page in
    // the app: both edits are kept, merged by the page itself, and the
    // merged text comes back to the file.
    drive_spine::pages::write(&p.doc, "# Ideas\n\nA key change.\n\nFrom the app.\n").unwrap();
    std::fs::write(&file, b"# Ideas\n\nA key change, up a tone.\n").unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert!(done.errors.is_empty(), "{:?}", done.errors);
    assert_eq!((done.merged, done.conflicts), (1, 0), "{done:?}");
    let merged = "# Ideas\n\nA key change, up a tone.\n\nFrom the app.\n";
    assert_eq!(drive_spine::pages::text(&p.doc), merged);
    assert_eq!(read(&file), merged.as_bytes());
    assert!(
        std::fs::read_dir(folder.join("Song B")).unwrap().all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("conflict")),
        "no conflict copy"
    );

    // Edited only on disk: the page follows.
    let level = a.reconcile(&w).await.unwrap();
    assert!(level.errors.is_empty(), "{:?}", level.errors);
    std::fs::write(&file, b"# Ideas\n\nKey change at the bridge.\n").unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.up, 1, "{done:?}");
    assert_eq!(
        drive_spine::pages::text(&p.doc),
        "# Ideas\n\nKey change at the bridge.\n"
    );
    // Edited only in the Drive: the file follows.
    drive_spine::pages::write(&p.doc, "# Ideas\n\nKey change at the bridge, then out.\n").unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.down, 1, "{done:?}");
    assert_eq!(
        read(&file),
        b"# Ideas\n\nKey change at the bridge, then out.\n"
    );
    assert_eq!(
        a.reconcile(&w).await.unwrap(),
        crate::working::Reconciled::default()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_note_saved_in_an_obsidian_vault_becomes_a_page() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    std::fs::create_dir_all(folder.join("Song A/.obsidian")).unwrap();
    std::fs::write(folder.join("Song A/.obsidian/app.json"), b"{}").unwrap();
    std::fs::write(folder.join("Song A/Chords.md"), b"# Chords\n\nG C D\n").unwrap();
    std::fs::write(folder.join("Song B/plain.md"), b"not in a vault").unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert!(done.errors.is_empty(), "{:?}", done.errors);
    let page = tree::resolve(&a.files, "Studio/Songs/Song A/Chords.md")
        .unwrap()
        .unwrap();
    assert!(!page.page.is_empty(), "a page");
    let p = crate::pages::open(&a, "Studio/Songs/Song A/Chords.md")
        .await
        .unwrap();
    assert_eq!(drive_spine::pages::text(&p.doc), "# Chords\n\nG C D\n");
    let plain = tree::resolve(&a.files, "Studio/Songs/Song B/plain.md")
        .unwrap()
        .unwrap();
    assert!(plain.page.is_empty(), "outside a vault, a file");
    assert_eq!(
        a.reconcile(&w).await.unwrap(),
        crate::working::Reconciled::default()
    );
}

/// A file bigger than a few pieces comes down to the working copy intact,
/// written beside it and checked before it replaces the old one
/// (drive#218: it was read whole into memory), and the cache is not
/// filled with a second copy of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_big_file_comes_down_to_the_disk_a_piece_at_a_time() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let big: Vec<u8> = (0..(crate::stream::PIECE * 2 + 4321))
        .map(|i| (i * 31 % 253) as u8)
        .collect();
    let h = drive_files::hash::of_bytes(&big);
    let audio = tree::resolve(&b.files, "Studio/Songs/Song A/Audio")
        .unwrap()
        .unwrap();
    let src = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(src.path(), &big).unwrap();
    b.put(src.path(), Some(audio.id), "kick.wav").await.unwrap();
    wait_until("the studio sees the laptop's take", || {
        tree_hash(&a, "Studio/Songs/Song A/Audio/kick.wav") == h
    })
    .await;
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.down, 1, "{done:?}");
    assert!(done.errors.is_empty(), "{:?}", done.errors);
    assert_eq!(read(&folder.join("Song A/Audio/kick.wav")), big);
    // The one it replaced is in the folder's trash, nothing half-written.
    let names: Vec<String> = std::fs::read_dir(folder.join("Song A/Audio"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, vec!["kick.wav".to_string()], "{names:?}");
    assert!(!a.is_cached(&h), "not also copied into the cache");
}

/// Whether the node is recorded as storing blob `h`.
fn on_node(a: &Agent, h: &str) -> bool {
    drive_files::space::holders(&a.space, h)
        .iter()
        .any(|(who, how)| who == "node" && how == "stored")
}

/// Points `a` at a node that is not there (blob uploads fail); returns
/// the real one, to point it back.
fn node_down(a: &Agent) -> String {
    let mut cfg = a.cfg.lock().unwrap();
    std::mem::replace(&mut cfg.node, "ws://127.0.0.1:1/sync".into())
}

/// A save made while the node is down is queued and reaches the node once
/// it is back (drive#263: it was tried once, then recorded as synced and
/// never sent again). It goes up a piece at a time from the file in place:
/// nothing is copied into the cache.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_made_while_the_node_is_down_reaches_it_once_it_is_back() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let node = node_down(&a);

    let take: Vec<u8> = (0..(crate::stream::PIECE * 2 + 999))
        .map(|i| (i * 17 % 251) as u8)
        .collect();
    let h = drive_files::hash::of_bytes(&take);
    std::fs::write(folder.join("Song A/Audio/take 2.wav"), &take).unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.up, 1, "{done:?}");
    assert!(done.errors.is_empty(), "{:?}", done.errors);
    assert_eq!(tree_hash(&a, "Studio/Songs/Song A/Audio/take 2.wav"), h);
    assert!(!on_node(&a, &h), "the node was down");
    assert!(a.pending.has(&h), "queued for the node");
    let line = report(&a, &w);
    assert!(
        line.contains("Sending 1 file (") && line.contains(&crate::human(take.len() as u64)),
        "{line}"
    );
    assert!(!a.is_cached(&h), "sent from the file in place, not a copy");
    // Meanwhile a peer that asks for it is served the file in place.
    assert_eq!(
        crate::apps::peer::blob_file(&a, None, &h).unwrap(),
        folder.join("Song A/Audio/take 2.wav")
    );

    // The node is back: the queue is tried again and the take lands.
    a.cfg.lock().unwrap().node = node;
    a.drain_pending(true).await;
    assert!(on_node(&a, &h), "the node holds the take");
    assert!(!a.pending.has(&h));
    // A retry can empty the queue without another reconcile.
    assert!(report(&a, &w).contains("Up to date"));
    assert_eq!(b.fetch_bytes(&h).await.unwrap(), take);
}

/// How a working copy stands is said to every device, and said again only
/// when it changed: a pass that did nothing writes nothing.
#[tokio::test(flavor = "multi_thread")]
async fn how_a_copy_stands_is_said_to_the_others_once() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    wait_until("the laptop knows how it stands", || {
        standing::of(&b.space, &w).is_some_and(|s| s.sending.files == 0 && s.error.is_none())
    })
    .await;
    let said = standing::of(&a.space, &w).unwrap();
    assert!(said.own_node, "the node is on this computer");
    a.reconcile(&w).await.unwrap();
    assert_eq!(standing::of(&a.space, &w).unwrap().at, said.at);

    // A take only this computer has, until it lands on the node.
    let node = node_down(&a);
    std::fs::write(folder.join("Song A/Audio/take 2.wav"), b"take two").unwrap();
    a.reconcile(&w).await.unwrap();
    a.drain_pending(true).await;
    wait_until("the laptop sees that it waits, and failed", || {
        a.say_waiting();
        standing::of(&b.space, &w)
            .is_some_and(|s| (s.sending.files, s.sending.bytes, s.sending.failed) == (1, 8, 1))
    })
    .await;
    a.cfg.lock().unwrap().node = node;
    a.drain_pending(true).await;
    wait_until("the laptop sees that it landed", || {
        a.say_waiting();
        standing::of(&b.space, &w).is_some_and(|s| s.sending.files == 0)
    })
    .await;
}

/// What waits outside every working copy is said of the device itself, and a
/// device that is no longer in the space is not put back by saying so.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_waiting_outside_the_copies_is_said_of_the_device() {
    let (a, _b, _folder, _keep) = owned().await;
    let (_w, _) = a.own("Studio/Songs").await.unwrap();
    node_down(&a);
    let src = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(src.path(), b"a loose idea").unwrap();
    a.put(src.path(), None, "idea.txt").await.unwrap();
    a.say_waiting();
    let queue = standing::of_queue(&a.space, "studio").unwrap();
    assert_eq!((queue.sending.files, queue.sending.bytes), (1, 12));
    assert_eq!(
        standing::of_device(&a.space, "studio")
            .unwrap()
            .sending
            .files,
        1
    );

    drive_files::space::remove_device(&a.space, "studio").unwrap();
    a.say_waiting();
    assert!(
        drive_files::space::devices(&a.space)
            .iter()
            .all(|d| d.id != "studio")
    );
}

/// Saved twice while the node is down: the first version's bytes are gone
/// from the disk, so it is let go of; the second reaches the node.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_overwritten_before_the_node_is_back_gives_way_to_the_newer_one() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let node = node_down(&a);

    let notes = folder.join("Song B/notes.txt");
    std::fs::write(&notes, b"first offline save").unwrap();
    a.reconcile(&w).await.unwrap();
    let first = drive_files::hash::of_bytes(b"first offline save");
    assert!(a.pending.has(&first));
    std::fs::write(&notes, b"second offline save, longer").unwrap();

    // The bytes of the first are gone: letting it go asks for the working
    // copy's next pass at once (the tree points at bytes no one holds until
    // it runs).
    a.cfg.lock().unwrap().node = node.clone();
    a.drain_pending(true).await;
    assert!(a.pending.list().is_empty(), "{:?}", a.pending.list());
    let asked = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        a.reconcile_soon.notified(),
    );
    asked.await.expect("a reconcile was asked for");
    a.reconcile(&w).await.unwrap();
    let second = drive_files::hash::of_bytes(b"second offline save, longer");
    a.drain_pending(true).await;
    assert!(on_node(&a, &second));

    // A pass that comes before the sender lets the older save go itself.
    let _ = node_down(&a);
    let third = drive_files::hash::of_bytes(b"third");
    std::fs::write(&notes, b"third").unwrap();
    a.reconcile(&w).await.unwrap();
    assert!(a.pending.has(&third));
    std::fs::write(&notes, b"the fourth save").unwrap();
    a.reconcile(&w).await.unwrap();
    let fourth = drive_files::hash::of_bytes(b"the fourth save");
    assert!(a.pending.has(&fourth) && !a.pending.has(&third));
    a.cfg.lock().unwrap().node = node;
    a.drain_pending(true).await;
    assert!(on_node(&a, &fourth));
    assert!(a.pending.list().is_empty(), "{:?}", a.pending.list());
}

/// A working copy's file that already reached the node, and that this
/// device's cache has no copy of, is still served to a peer from the file
/// in place, looked up in the last-sync record (drive#263: only files
/// still queued for the node were). A file saved by a later pass is found
/// too.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_already_on_the_node_is_served_to_a_peer_from_the_working_copy() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let kick = tree_hash(&a, "Studio/Songs/Song A/Audio/kick.wav");
    assert!(on_node(&a, &kick), "the node holds it");
    assert!(!a.pending.has(&kick), "not queued");
    assert!(!a.is_cached(&kick), "no copy in the cache");
    assert_eq!(
        crate::apps::peer::blob_file(&a, None, &kick).unwrap(),
        folder.join("Song A/Audio/kick.wav")
    );

    std::fs::write(folder.join("Song B/lyrics.txt"), b"verse one").unwrap();
    a.reconcile(&w).await.unwrap();
    let lyrics = drive_files::hash::of_bytes(b"verse one");
    assert!(on_node(&a, &lyrics));
    assert!(!a.is_cached(&lyrics));
    assert_eq!(
        crate::apps::peer::blob_file(&a, None, &lyrics).unwrap(),
        folder.join("Song B/lyrics.txt")
    );
}

/// A working copy's file changed on disk since its last sync no longer has
/// the bytes the record says: it is not offered for them.
#[tokio::test(flavor = "multi_thread")]
async fn a_working_copy_file_changed_since_its_sync_is_not_served() {
    let (a, _b, folder, _keep) = owned().await;
    a.own("Studio/Songs").await.unwrap();
    let kick = tree_hash(&a, "Studio/Songs/Song A/Audio/kick.wav");
    let notes = tree_hash(&a, "Studio/Songs/Song B/notes.txt");
    assert!(crate::apps::peer::blob_file(&a, None, &kick).is_ok());
    assert!(crate::apps::peer::blob_file(&a, None, &notes).is_ok());

    // Another size; and the same size, saved later.
    std::fs::write(folder.join("Song A/Audio/kick.wav"), vec![9u8; 1000]).unwrap();
    let f = std::fs::File::options()
        .write(true)
        .open(folder.join("Song B/notes.txt"))
        .unwrap();
    f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(5))
        .unwrap();
    assert!(crate::apps::peer::blob_file(&a, None, &kick).is_err());
    assert!(crate::apps::peer::blob_file(&a, None, &notes).is_err());
}

// ── Ways to lose a file ─────────────────────────────────────────────────

/// A folder of a working copy moved to another disk and linked back, and a
/// folder this user may not read: their files are still there.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_that_became_a_link_or_unreadable_is_not_a_deletion() {
    use std::os::unix::fs::PermissionsExt;
    let (a, _b, folder, keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let away = keep[3].path().join("bigger disk");
    std::fs::rename(folder.join("Song A/Audio"), &away).unwrap();
    std::os::unix::fs::symlink(&away, folder.join("Song A/Audio")).unwrap();
    let locked = folder.join("Song B");
    std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o000)).unwrap();
    // (Root reads it anyway: then there is only the link to look at.)
    let unreadable = std::fs::read_dir(&locked).is_err();

    let done = a.reconcile(&w).await.unwrap();
    std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o755)).unwrap();
    assert_eq!((done.trashed, done.down), (0, 0), "{done:?}");
    assert_eq!(!done.errors.is_empty(), unreadable, "{:?}", done.errors);
    for rel in ["Song A/Audio/kick.wav", "Song B/notes.txt"] {
        assert!(
            !tree_hash(&a, &format!("Studio/Songs/{rel}")).is_empty(),
            "{rel}"
        );
    }
    // Nothing was written through the link either.
    assert_eq!(std::fs::read_dir(&away).unwrap().count(), 1);

    // Back as a folder: in step, nothing to do.
    std::fs::remove_file(folder.join("Song A/Audio")).unwrap();
    std::fs::rename(&away, folder.join("Song A/Audio")).unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done, crate::working::Reconciled::default());
}

/// An external disk that is not connected leaves an empty mount point. A
/// small working copy (fewer files than one pass may trash) keeps them all.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_mount_point_is_not_a_deletion() {
    let (a, b, folder, keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let unplugged = keep[3].path().join("unplugged");
    std::fs::rename(&folder, &unplugged).unwrap();
    std::fs::create_dir(&folder).unwrap();
    // Meanwhile a file is added elsewhere: not written into the mount point.
    put(&b, "Studio/Songs/Song B", "new.txt", b"added elsewhere").await;
    in_tree(&a, "Studio/Songs/Song B/new.txt", b"added elsewhere").await;

    let e = a.reconcile(&w).await.unwrap_err();
    assert!(e.contains("is its disk connected"), "{e}");
    assert!(report(&a, &w).contains("Not synced: "));
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    assert!(!tree_hash(&a, "Studio/Songs/Song A/Song A.rpp").is_empty());

    std::fs::remove_dir(&folder).unwrap();
    std::fs::rename(&unplugged, &folder).unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.trashed, done.down), (0, 1), "{done:?}");
}

/// `bytes` saved as `dir/name` by another device.
async fn put(b: &Agent, dir: &str, name: &str, bytes: &[u8]) {
    wait_until("the other device sees the folder", || {
        tree::resolve(&b.files, dir).is_some()
    })
    .await;
    let parent = tree::resolve(&b.files, dir).unwrap().unwrap().id;
    let src = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(src.path(), bytes).unwrap();
    b.put(src.path(), Some(parent), name).await.unwrap();
}

/// Wait until `a`'s tree has `bytes` at `rel`.
async fn in_tree(a: &Agent, rel: &str, bytes: &[u8]) {
    let h = drive_files::hash::of_bytes(bytes);
    wait_until(rel, || tree_hash(a, rel) == h).await;
}

fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    out.sort();
    out
}

fn state_file(a: &Agent, w: &working::WorkingCopy) -> std::path::PathBuf {
    a.dir
        .join("working")
        .join(format!("{}.json", w.root.replace(['@', '/'], "_")))
}

/// When a pass says a file is synced, the tree that says so is on this
/// disk: read back at once, as after a power cut.
#[tokio::test(flavor = "multi_thread")]
async fn the_view_of_the_last_sync_is_never_ahead_of_the_saved_tree() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    for i in 0..5 {
        let text = format!("mix {i}");
        std::fs::write(folder.join("Song B/notes.txt"), &text).unwrap();
        a.reconcile(&w).await.unwrap();
        let view = super::state::View::load(&state_file(&a, &w));
        let saved = crate::locate::read_copy(&a.dir, &a.files_id).unwrap();
        assert!(view.seen.is_in(&saved), "pass {i}: the tree was not saved");
        let h = drive_files::hash::of_bytes(text.as_bytes());
        assert_eq!(view.files["Song B/notes.txt"].hash, h);
        let e = tree::resolve(&saved, "Studio/Songs/Song B/notes.txt")
            .flatten()
            .unwrap();
        assert_eq!(e.hash, h);
    }
}

/// The disk is full: the tree cannot be saved, so the view stays as it was
/// and says so; once there is room everything is found again.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_that_cannot_save_the_tree_records_nothing_as_synced() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let before = super::state::View::load(&state_file(&a, &w));
    let (docs, away) = (a.dir.join("state/docs"), a.dir.join("state/away"));
    std::fs::rename(&docs, &away).unwrap();
    std::fs::write(&docs, b"no room").unwrap();
    std::fs::write(folder.join("Song B/notes.txt"), b"saved on a full disk").unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert!(
        done.errors.iter().any(|e| e.contains("could not be saved")),
        "{done:?}"
    );
    assert_eq!(super::state::View::load(&state_file(&a, &w)), before);

    std::fs::remove_file(&docs).unwrap();
    std::fs::rename(&away, &docs).unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert!(done.errors.is_empty(), "{done:?}");
    assert_eq!(done.conflicts, 0, "{done:?}");
    assert_eq!(
        read(&folder.join("Song B/notes.txt")),
        b"saved on a full disk"
    );
    let view = super::state::View::load(&state_file(&a, &w));
    assert!(
        view.seen
            .is_in(&crate::locate::read_copy(&a.dir, &a.files_id).unwrap())
    );
}

/// An earlier Drive could keep the view and lose the tree's change in a
/// crash. The version before the edit is then not put over the edit, and a
/// file the tree never got does not stop the working copy for good.
#[tokio::test(flavor = "multi_thread")]
async fn a_view_ahead_of_a_tree_that_lost_changes_keeps_every_version() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let state = state_file(&a, &w);
    // As if two saves had been recorded as synced, and the crash took the
    // tree's record of them: an edit, and a new file.
    std::fs::write(folder.join("Song B/notes.txt"), b"the edit").unwrap();
    std::fs::write(folder.join("Song B/new.txt"), b"a new file").unwrap();
    let mut view = super::state::View::load(&state);
    for (rel, id) in [
        (
            "Song B/notes.txt",
            view.files["Song B/notes.txt"].id.clone(),
        ),
        ("Song B/new.txt", "99@4242".to_string()),
    ] {
        let d = super::disk_now(&folder.join(rel)).unwrap();
        let h = drive_files::hash::of_bytes(&read(&folder.join(rel)));
        view.files
            .insert(rel.into(), super::plan::Synced::of(&id, &h, &d, Vec::new()));
    }
    let ahead = a.files.fork();
    ahead.get_map("lost").insert("k", 1).unwrap();
    ahead.commit();
    view.seen.tree_at = ahead.oplog_vv().encode();
    view.save(&state).unwrap();
    a.drive.synced(&a.files_id).await;

    // At first they may only be late (another process still sends them).
    let late = a.reconcile(&w).await.unwrap_err();
    assert!(late.contains("behind the last sync"), "{late}");
    let done = a.reconcile(&w).await.unwrap();
    assert!(done.errors.is_empty(), "{done:?}");
    in_tree(&a, "Studio/Songs/Song B/new.txt", b"a new file").await;
    let texts: Vec<Vec<u8>> = names(&folder.join("Song B"))
        .iter()
        .map(|n| read(&folder.join("Song B").join(n)))
        .collect();
    for want in [&b"the edit"[..], b"bridge twice", b"a new file"] {
        assert!(texts.iter().any(|t| t == want), "{done:?}");
    }
    // Level from here on.
    assert_eq!(
        a.reconcile(&w).await.unwrap(),
        crate::working::Reconciled::default()
    );
}

/// A folder renamed on disk while its files still wait to be uploaded: the
/// same folder of the Drive under its new name, its files the same files,
/// the old name gone, and every byte reaches the node.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_renamed_while_its_files_upload_loses_nothing() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let kick = tree::resolve(&a.files, "Studio/Songs/Song A/Audio/kick.wav")
        .flatten()
        .unwrap();
    let node = node_down(&a);
    for i in 0..25 {
        let take = folder.join(format!("Song A/Audio/take {i:02}.wav"));
        std::fs::write(take, format!("take {i}")).unwrap();
    }
    a.reconcile(&w).await.unwrap();
    assert_eq!(a.pending.list().len(), 25);

    std::fs::rename(folder.join("Song A"), folder.join("Song A (final)")).unwrap();
    // The sender comes by before the next pass: nothing is let go of.
    a.drain_pending(true).await;
    assert_eq!(a.pending.list().len(), 25, "nothing is let go of");
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.trashed, done.held_back.count()), (0, 0), "{done:?}");
    assert!(done.errors.is_empty(), "{done:?}");
    let moved = tree::resolve(&a.files, "Studio/Songs/Song A (final)/Audio/kick.wav")
        .flatten()
        .unwrap();
    assert_eq!(moved.id, kick.id);
    assert!(tree::resolve(&a.files, "Studio/Songs/Song A").is_none());

    a.cfg.lock().unwrap().node = node;
    a.drain_pending(true).await;
    assert!(a.pending.list().is_empty(), "{:?}", a.pending.list());
    let rel = "Studio/Songs/Song A (final)/Audio/take 07.wav";
    in_tree(&b, rel, b"take 7").await;
    assert_eq!(b.fetch_bytes(&tree_hash(&b, rel)).await.unwrap(), b"take 7");
}

/// One file renamed before its upload: the upload follows it.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_renamed_or_removed_before_its_upload_is_still_sent() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let node = node_down(&a);
    std::fs::write(folder.join("Song B/take.wav"), b"a new take").unwrap();
    std::fs::write(folder.join("Song B/other.wav"), b"another take").unwrap();
    a.reconcile(&w).await.unwrap();
    std::fs::rename(
        folder.join("Song B/take.wav"),
        folder.join("Song B/best take.wav"),
    )
    .unwrap();
    // The other is put in the Drive's Trash before its bytes went anywhere.
    let other = tree::resolve(&a.files, "Studio/Songs/Song B/other.wav")
        .flatten()
        .unwrap();
    tree::trash(&a.files, other.id).unwrap();
    a.drain_pending(true).await;
    let done = a.reconcile(&w).await.unwrap();
    assert!(done.errors.is_empty(), "{done:?}");
    assert!(folder.join(".drive-trash/Song B/other.wav").exists());

    a.cfg.lock().unwrap().node = node;
    a.drain_pending(true).await;
    in_tree(&b, "Studio/Songs/Song B/best take.wav", b"a new take").await;
    for bytes in [&b"a new take"[..], b"another take"] {
        let h = drive_files::hash::of_bytes(bytes);
        assert!(on_node(&a, &h));
        assert_eq!(b.fetch_bytes(&h).await.unwrap(), bytes);
    }
}

/// The record that a file is synced while its bytes are neither at the node
/// nor queued (an earlier Drive forgot them): the next pass queues it.
#[tokio::test(flavor = "multi_thread")]
async fn a_synced_file_whose_bytes_are_nowhere_else_is_queued_again() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let node = node_down(&a);
    std::fs::write(folder.join("Song B/take.wav"), b"forgotten").unwrap();
    a.reconcile(&w).await.unwrap();
    let h = drive_files::hash::of_bytes(b"forgotten");
    a.pending.done(&h);
    a.reconcile(&w).await.unwrap();
    assert!(a.pending.has(&h));
    a.cfg.lock().unwrap().node = node;
    a.drain_pending(true).await;
    assert!(on_node(&a, &h));
}

/// Folders renamed or removed in the Drive do not stay behind on disk, nor
/// come back as empty folders in the Drive.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_renamed_or_removed_in_the_drive_goes_from_the_disk_too() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let id = |rel: &str| tree::resolve(&a.files, rel).flatten().unwrap().id;
    let songs = id("Studio/Songs");
    tree::rename(&a.files, id("Studio/Songs/Song A"), Some(songs), "Fire").unwrap();
    tree::trash(&a.files, id("Studio/Songs/Song B")).unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert!(done.errors.is_empty(), "{done:?}");
    assert_eq!((done.moved, done.trashed), (2, 1), "{done:?}");
    assert_eq!(names(&folder), [".drive-trash", "Fire"]);
    assert!(folder.join(".drive-trash/Song B/notes.txt").exists());
    a.reconcile(&w).await.unwrap();
    let left: Vec<String> = tree::children(&a.files, Some(songs))
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(left, ["Fire"]);

    // And the other way: an empty folder removed here.
    std::fs::create_dir(folder.join("Fire/Bounces")).unwrap();
    a.reconcile(&w).await.unwrap();
    assert!(tree::resolve(&a.files, "Studio/Songs/Fire/Bounces").is_some());
    std::fs::remove_dir(folder.join("Fire/Bounces")).unwrap();
    a.reconcile(&w).await.unwrap();
    assert!(tree::resolve(&a.files, "Studio/Songs/Fire/Bounces").is_none());
}

/// A file only touched here (copied back, unpacked again) does not set
/// aside the change made elsewhere; one changed under the same size and
/// time does count as changed.
#[tokio::test(flavor = "multi_thread")]
async fn the_bytes_say_whether_a_file_changed_not_its_date() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let notes = folder.join("Song B/notes.txt");
    let set_time = |p: &Path, t: std::time::SystemTime| {
        let f = std::fs::File::options().write(true).open(p).unwrap();
        f.set_modified(t).unwrap();
    };
    set_time(&notes, std::time::SystemTime::UNIX_EPOCH);
    put(&b, "Studio/Songs/Song B", "notes.txt", b"from the laptop").await;
    in_tree(&a, "Studio/Songs/Song B/notes.txt", b"from the laptop").await;
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.down, done.conflicts), (1, 0), "{done:?}");
    assert_eq!(read(&notes), b"from the laptop");

    // `cp -p` of another file with as many bytes and the same date.
    let was = std::fs::metadata(&notes).unwrap().modified().unwrap();
    std::fs::write(&notes, b"FROM THE STUDIO").unwrap();
    set_time(&notes, was);
    a.reconcile(&w).await.unwrap();
    assert_eq!(
        tree_hash(&a, "Studio/Songs/Song B/notes.txt"),
        drive_files::hash::of_bytes(b"FROM THE STUDIO")
    );
}

/// The agent stopped while a new file uploaded: the tree has its name and
/// no bytes. The file keeps its name; no empty one is put in its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_whose_upload_was_cut_short_keeps_its_name() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let song = tree::resolve(&a.files, "Studio/Songs/Song B")
        .flatten()
        .unwrap();
    let id = tree::create_file(&a.files, Some(song.id), "take.wav").unwrap();
    // Long enough ago that nobody can still be writing it.
    let two_days = 2 * 24 * 60 * 60 * 1000;
    a.files
        .get_tree("files")
        .get_meta(id)
        .unwrap()
        .insert("mtime", drive_files::now_ms() - two_days)
        .unwrap();
    a.commit_files();
    std::fs::write(folder.join("Song B/take.wav"), b"a long take").unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.conflicts, done.down), (0, 0), "{done:?}");
    assert_eq!(names(&folder.join("Song B")), ["notes.txt", "take.wav"]);
    assert_eq!(read(&folder.join("Song B/take.wav")), b"a long take");
    in_tree(&a, "Studio/Songs/Song B/take.wav", b"a long take").await;
}

/// What comes down is never put over something else a person has there.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_link_at_the_name_is_not_replaced() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    std::os::unix::fs::symlink("notes.txt", folder.join("Song B/today.txt")).unwrap();
    put(&b, "Studio/Songs/Song B", "today.txt", b"from the laptop").await;
    in_tree(&a, "Studio/Songs/Song B/today.txt", b"from the laptop").await;
    a.reconcile(&w).await.unwrap();
    a.reconcile(&w).await.unwrap();
    assert!(folder.join("Song B/today.txt").is_symlink());
    assert!(!tree_hash(&a, "Studio/Songs/Song B/today.txt").is_empty());
}

/// The mount point of a disk that is not connected, with a file some
/// program left in it: still not every file deleted, and nothing is written
/// there.
#[tokio::test(flavor = "multi_thread")]
async fn a_stray_file_in_a_mount_point_is_not_a_deletion_of_the_rest() {
    let (a, b, folder, keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    std::fs::rename(&folder, keep[3].path().join("unplugged")).unwrap();
    std::fs::create_dir_all(folder.join("Backups")).unwrap();
    std::fs::write(folder.join("Backups/autosave.rpp"), b"stray").unwrap();
    put(&b, "Studio/Songs/Song B", "new.txt", b"added elsewhere").await;
    in_tree(&a, "Studio/Songs/Song B/new.txt", b"added elsewhere").await;

    let e = a.reconcile(&w).await.unwrap_err();
    assert!(e.contains("is its disk connected"), "{e}");
    assert_eq!(names(&folder), ["Backups"]);
    for rel in ["Song A/Song A.rpp", "Song B/notes.txt"] {
        let rel = format!("Studio/Songs/{rel}");
        assert!(!tree_hash(&a, &rel).is_empty(), "{rel}");
    }
}

/// Edited here while its folder is renamed elsewhere: the folder is renamed
/// here too, and the edit is in it, not left alone in the old folder.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_follows_its_folder_renamed_elsewhere() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    std::fs::write(folder.join("Song A/Song A.rpp"), b"newest mix here").unwrap();
    let song = tree::resolve(&a.files, "Studio/Songs/Song A")
        .unwrap()
        .unwrap();
    let above = tree::parent_of(&a.files, song.id);
    tree::rename(&a.files, song.id, above, "Fire").unwrap();
    a.commit_files();

    a.reconcile(&w).await.unwrap();
    a.reconcile(&w).await.unwrap();
    assert!(!folder.join("Song A").exists(), "{:?}", names(&folder));
    assert_eq!(read(&folder.join("Fire/Song A.rpp")), b"newest mix here");
    assert!(folder.join("Fire/Audio/kick.wav").is_file());
    assert_eq!(
        tree_hash(&a, "Studio/Songs/Fire/Song A.rpp"),
        drive_files::hash::of_bytes(b"newest mix here")
    );
    assert!(tree::resolve(&a.files, "Studio/Songs/Song A").is_none());
}

/// Renamed here while it is edited elsewhere: one file, with the new name
/// and the new bytes.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_renamed_here_and_edited_elsewhere_is_one_file_with_both() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let before = tree::resolve(&a.files, "Studio/Songs/Song B/notes.txt")
        .unwrap()
        .unwrap();
    put(&b, "Studio/Songs/Song B", "notes.txt", b"edited elsewhere").await;
    in_tree(&a, "Studio/Songs/Song B/notes.txt", b"edited elsewhere").await;
    std::fs::rename(
        folder.join("Song B/notes.txt"),
        folder.join("Song B/form.txt"),
    )
    .unwrap();

    a.reconcile(&w).await.unwrap();
    a.reconcile(&w).await.unwrap();
    assert_eq!(names(&folder.join("Song B")), ["form.txt"]);
    assert_eq!(read(&folder.join("Song B/form.txt")), b"edited elsewhere");
    let after = tree::resolve(&a.files, "Studio/Songs/Song B/form.txt")
        .unwrap()
        .unwrap();
    assert_eq!(after.id, before.id, "the same file of the Drive");
}

/// A document that was a folder and is now saved as one file with the same
/// name (programs that write packages do) reaches the Drive.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_saved_as_one_file_goes_up() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    std::fs::remove_dir_all(folder.join("Song B")).unwrap();
    std::fs::write(folder.join("Song B"), b"one file now").unwrap();
    for _ in 0..3 {
        a.reconcile(&w).await.unwrap();
    }
    assert_eq!(
        tree_hash(&a, "Studio/Songs/Song B"),
        drive_files::hash::of_bytes(b"one file now")
    );
    assert_eq!(a.reconcile(&w).await.unwrap().errors, Vec::<String>::new());
}

/// A file made elsewhere at a path this pass is about to put a new file at:
/// nothing takes its place; the next pass keeps both.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_made_elsewhere_during_the_pass_is_not_replaced() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    std::fs::write(folder.join("Song B/mix.txt"), b"made here").unwrap();
    // The pass has looked at the tree; now the other device's file arrives.
    put(&b, "Studio/Songs/Song B", "mix.txt", b"made elsewhere").await;
    in_tree(&a, "Studio/Songs/Song B/mix.txt", b"made elsewhere").await;
    let (disk, in_tree_then) = (Default::default(), Default::default());
    let mut pass = super::Pass {
        root: tree::parse_id(&w.root).unwrap(),
        folder: &folder,
        folder_id: super::folder_id(&folder),
        disk: &disk,
        tree: &in_tree_then,
        tree_dirs: Default::default(),
        vanished: Default::default(),
        last: Default::default(),
        changed_folders: Default::default(),
        done: Default::default(),
    };
    let e = a.up("Song B/mix.txt", None, &mut pass).await.unwrap_err();
    assert!(e.contains("next time"), "{e}");
    let there = tree_hash(&a, "Studio/Songs/Song B/mix.txt");
    assert_eq!(there, drive_files::hash::of_bytes(b"made elsewhere"));

    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.conflicts, 1, "{done:?}");
    assert_eq!(read(&folder.join("Song B/mix.txt")), b"made here");
    let theirs = conflicts_in(&folder.join("Song B"));
    let theirs = folder.join("Song B").join(&theirs[0]);
    assert_eq!(read(&theirs), b"made elsewhere");
    assert_eq!(
        names(&folder.join("Song B")).len(),
        3,
        "both, and the notes"
    );
}

/// The view cannot be written (a full disk) while everything else works:
/// what was synced is remembered, so the person's next save is an edit and
/// not a second version beside the first.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_view_that_cannot_be_saved_makes_no_conflicts() {
    use std::os::unix::fs::PermissionsExt;
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let views = a.dir.join("working");
    let allow = |mode| {
        std::fs::set_permissions(&views, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    allow(0o555);
    for text in ["first mix", "second mix, longer", "third"] {
        std::fs::write(folder.join("Song B/notes.txt"), text).unwrap();
        let done = a.reconcile(&w).await.unwrap();
        assert!(!done.errors.is_empty(), "it says so: {done:?}");
        assert_eq!((done.conflicts, done.down), (0, 0), "{done:?}");
        let h = drive_files::hash::of_bytes(text.as_bytes());
        assert_eq!(tree_hash(&a, "Studio/Songs/Song B/notes.txt"), h);
        assert_eq!(read(&folder.join("Song B/notes.txt")), text.as_bytes());
    }
    allow(0o755);
    let done = a.reconcile(&w).await.unwrap();
    assert!(done.errors.is_empty(), "{done:?}");
    assert_eq!(names(&folder.join("Song B")), ["notes.txt"]);
    let view = super::state::View::load(&state_file(&a, &w));
    let h = drive_files::hash::of_bytes(b"third");
    assert_eq!(view.files["Song B/notes.txt"].hash, h);
}

/// Another computer made a file's entry and is still copying its bytes: no
/// empty file is made here, and the whole one comes once it is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_still_being_written_elsewhere_is_left_alone() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    wait_until("the laptop sees the folder", || {
        tree::resolve(&b.files, "Studio/Songs/Song B").is_some()
    })
    .await;
    let song = tree::resolve(&b.files, "Studio/Songs/Song B")
        .flatten()
        .unwrap();
    tree::create_file(&b.files, Some(song.id), "long take.wav").unwrap();
    b.commit_files();
    let rel = "Studio/Songs/Song B/long take.wav";
    wait_until("the studio sees the entry", || {
        tree::resolve(&a.files, rel).is_some()
    })
    .await;
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.down, done.trashed), (0, 0), "{done:?}");
    assert_eq!(names(&folder.join("Song B")), ["notes.txt"]);

    put(&b, "Studio/Songs/Song B", "long take.wav", b"all of it").await;
    in_tree(&a, rel, b"all of it").await;
    a.reconcile(&w).await.unwrap();
    assert_eq!(read(&folder.join("Song B/long take.wav")), b"all of it");
}

/// Only the capitals of a folder change, in the Drive and then on disk: one
/// folder on both sides, with its files, also on a disk that does not tell
/// capitals apart.
#[tokio::test(flavor = "multi_thread")]
async fn a_folders_new_capitals_reach_the_other_side() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let in_drive = |a: &Agent| -> Vec<String> {
        let songs = tree::resolve(&a.files, "Studio/Songs").flatten().unwrap();
        let children = tree::children(&a.files, Some(songs.id));
        let mut names: Vec<String> = children.into_iter().map(|e| e.name).collect();
        names.sort();
        names
    };
    let on_disk = |folder: &Path| -> Vec<String> {
        let mut names = names(folder);
        names.retain(|n| n != ".drive-trash");
        names
    };
    let songs = tree::resolve(&a.files, "Studio/Songs").flatten().unwrap();
    let b_id = tree::resolve(&a.files, "Studio/Songs/Song B")
        .flatten()
        .unwrap()
        .id;
    tree::rename(&a.files, b_id, Some(songs.id), "SONG B").unwrap();
    for _ in 0..3 {
        let done = a.reconcile(&w).await.unwrap();
        assert_eq!((done.trashed, done.conflicts), (0, 0), "{done:?}");
        assert!(done.errors.is_empty(), "{done:?}");
    }
    assert_eq!(on_disk(&folder), ["SONG B", "Song A"]);
    assert_eq!(in_drive(&a), ["SONG B", "Song A"]);
    assert_eq!(read(&folder.join("SONG B/notes.txt")), b"bridge twice");

    std::fs::rename(folder.join("SONG B"), folder.join("song b")).unwrap();
    for _ in 0..3 {
        let done = a.reconcile(&w).await.unwrap();
        assert_eq!((done.trashed, done.conflicts), (0, 0), "{done:?}");
        assert!(done.errors.is_empty(), "{done:?}");
    }
    assert_eq!(on_disk(&folder), ["Song A", "song b"]);
    assert_eq!(in_drive(&a), ["Song A", "song b"]);
    let notes = tree::resolve(&a.files, "Studio/Songs/song b/notes.txt").flatten();
    assert_eq!(
        notes.unwrap().hash,
        drive_files::hash::of_bytes(b"bridge twice")
    );
}

/// Every file of a small folder deleted by a person, in the folder that was
/// there all along: that is no missing disk, and it goes through.
#[tokio::test(flavor = "multi_thread")]
async fn deleting_every_file_of_the_same_folder_goes_through() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let notes = tree::resolve(&a.files, "Studio/Songs/Song B/notes.txt")
        .flatten()
        .unwrap()
        .id;
    for song in ["Song A", "Song B"] {
        std::fs::remove_dir_all(folder.join(song)).unwrap();
    }
    let done = a.reconcile(&w).await.unwrap();
    assert!(done.errors.is_empty(), "{done:?}");
    assert_eq!(done.trashed, 3, "{done:?}");
    assert!(tree::resolve(&a.files, "Studio/Songs/Song B/notes.txt").is_none());
    // In the Drive's Trash, with their bytes.
    assert!(tree::in_trash(&a.files, notes));
    let h = drive_files::hash::of_bytes(b"bridge twice");
    assert_eq!(a.fetch_bytes(&h).await.unwrap(), b"bridge twice");
}

/// Two versions of a page's text as they are on both computers.
async fn page_text(a: &Agent, path: &str) -> String {
    match crate::pages::open(a, path).await {
        Ok(p) => drive_spine::pages::text(&p.doc),
        Err(_) => String::new(),
    }
}

/// A note saved in an editor here reaches the other computer, without the
/// connection having to drop first.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_saved_on_disk_reaches_the_other_computer() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let at = "Studio/Songs/Song B/Ideas.md";
    let made = crate::pages::create(&a, at, "# Ideas\n\nOne.\n").await;
    made.unwrap();
    a.reconcile(&w).await.unwrap();
    for text in ["# Ideas\n\nOne, two.\n", "# Ideas\n\nOne, two, three.\n"] {
        std::fs::write(folder.join("Song B/Ideas.md"), text).unwrap();
        let done = a.reconcile(&w).await.unwrap();
        assert_eq!(done.up, 1, "{done:?}");
        let mut there = String::new();
        for _ in 0..200 {
            there = page_text(&b, at).await;
            if there == text {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(there, text);
    }
}

/// Somebody types in the app between two saves of an editor here that has
/// not read the note again: what they typed stays.
#[tokio::test(flavor = "multi_thread")]
async fn typing_elsewhere_survives_an_editor_that_did_not_reload() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let at = "Studio/Songs/Song B/Ideas.md";
    let p = crate::pages::create(&a, at, "One.\n\nTwo.\n")
        .await
        .unwrap();
    a.reconcile(&w).await.unwrap();
    let id = tree::resolve(&a.files, at).unwrap().unwrap();
    let base = drive_spine::pages::version(&p.doc);

    // The app's edit arrives as the file is merged: the version that comes
    // back is the file's, without it.
    drive_spine::pages::write(&p.doc, "One.\n\nTwo.\n\nFrom the app.\n").unwrap();
    p.doc.commit();
    let text = "One, saved.\n\nTwo.\n";
    let at_file = a.merge_page(&id.page, &base, text).await.unwrap();
    let fork = p.doc.fork_at(&loro::Frontiers::decode(&at_file).unwrap());
    assert_eq!(drive_spine::pages::text(&fork.unwrap()), text);
    let next = "One, saved twice.\n\nTwo.\n";
    a.merge_page(&id.page, &at_file, next).await.unwrap();
    assert_eq!(
        drive_spine::pages::text(&p.doc),
        "One, saved twice.\n\nTwo.\n\nFrom the app.\n"
    );
    a.reconcile(&w).await.unwrap();
    let file = std::fs::read_to_string(folder.join("Song B/Ideas.md")).unwrap();
    assert_eq!(file, "One, saved twice.\n\nTwo.\n\nFrom the app.\n");
}

/// The merged text of a note cannot be written back (the folder is not
/// writable): the next passes do not merge the same edit in again.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_merge_that_cannot_be_written_back_is_made_once() {
    use std::os::unix::fs::PermissionsExt;
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let at = "Studio/Songs/Song B/Ideas.md";
    let p = crate::pages::create(&a, at, "One.\n\nTwo.\n")
        .await
        .unwrap();
    a.reconcile(&w).await.unwrap();
    drive_spine::pages::write(&p.doc, "One.\n\nTwo.\n\nFrom the app.\n").unwrap();
    p.doc.commit();
    std::fs::write(folder.join("Song B/Ideas.md"), "One, here.\n\nTwo.\n").unwrap();
    let mode = |m| std::fs::Permissions::from_mode(m);
    std::fs::set_permissions(folder.join("Song B"), mode(0o555)).unwrap();
    let mut errors = 0;
    for _ in 0..3 {
        errors += a.reconcile(&w).await.unwrap().errors.len();
    }
    std::fs::set_permissions(folder.join("Song B"), mode(0o755)).unwrap();
    let both = "One, here.\n\nTwo.\n\nFrom the app.\n";
    assert_eq!(drive_spine::pages::text(&p.doc), both);
    // (As root nothing is refused.)
    if errors > 0 {
        a.reconcile(&w).await.unwrap();
    }
    assert_eq!(read(&folder.join("Song B/Ideas.md")), both.as_bytes());
}

/// Drive stopped between a new note's name and its text: the note keeps its
/// name, and there is no empty one beside a conflict copy.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_note_whose_text_did_not_follow_keeps_its_name() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    std::fs::create_dir_all(folder.join("Song B/.obsidian")).unwrap();
    std::fs::write(folder.join("Song B/Chords.md"), b"G C D\n").unwrap();
    let song = tree::resolve(&a.files, "Studio/Songs/Song B").unwrap();
    let page = drive_spine::pages::new_id(&a.files, 1);
    tree::create_page(&a.files, song.map(|e| e.id), "Chords.md", &page).unwrap();
    a.commit_files();
    // (Known to be empty once the node has answered.)
    let doc = drive_spine::pages::page_doc("home", &page);
    a.drive.open(&doc).await;
    a.drive.synced(&doc).await;
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done.conflicts, 0, "{done:?}");
    assert!(conflicts_in(&folder.join("Song B")).is_empty());
    assert_eq!(read(&folder.join("Song B/Chords.md")), b"G C D\n");
    assert_eq!(
        page_text(&a, "Studio/Songs/Song B/Chords.md").await,
        "G C D\n"
    );
}

/// A page whose last synced version is on no computer any more: its file is
/// not left alone for ever, and neither text is lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_whose_last_version_is_lost_goes_on_with_both_texts() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let at = "Studio/Songs/Song B/Ideas.md";
    let page = crate::pages::create(&a, at, "In the Drive.\n")
        .await
        .unwrap();
    // (Nothing is lost before the node has answered.)
    a.drive.synced(&page.doc_id).await;
    a.reconcile(&w).await.unwrap();
    // The view names a version nobody has.
    let other = loro::LoroDoc::new();
    let synced = "What was synced last.\n";
    drive_spine::pages::write(&other, synced).unwrap();
    other.commit();
    let file = folder.join("Song B/Ideas.md");
    std::fs::write(&file, b"On disk.\n").unwrap();
    let state = state_file(&a, &w);
    let mut view = super::state::View::load(&state);
    let s = view.files.get_mut("Song B/Ideas.md").unwrap();
    s.page_at = drive_spine::pages::version(&other);
    s.hash = drive_files::hash::of_bytes(synced.as_bytes());
    view.save(&state).unwrap();

    a.reconcile(&w).await.unwrap();
    a.reconcile(&w).await.unwrap();
    let kept = conflicts_in(&folder.join("Song B"));
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(read(&file), b"In the Drive.\n");
    assert_eq!(read(&folder.join("Song B").join(&kept[0])), b"On disk.\n");
    // Edits go on from here.
    std::fs::write(&file, b"In the Drive, more.\n").unwrap();
    assert_eq!(a.reconcile(&w).await.unwrap().up, 1);
    assert_eq!(page_text(&a, at).await, "In the Drive, more.\n");
}

/// A folder made here with the name of a file made elsewhere: what is in
/// the folder goes up, and the file comes down beside it.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_with_the_name_of_a_file_made_elsewhere_goes_up() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    put(&b, "Studio/Songs/Song B", "Mix", b"a file").await;
    in_tree(&a, "Studio/Songs/Song B/Mix", b"a file").await;
    std::fs::create_dir(folder.join("Song B/Mix")).unwrap();
    std::fs::write(folder.join("Song B/Mix/take.wav"), b"a take").unwrap();
    a.reconcile(&w).await.unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert!(done.errors.is_empty(), "{done:?}");
    let take = tree_hash(&a, "Studio/Songs/Song B/Mix/take.wav");
    assert_eq!(take, drive_files::hash::of_bytes(b"a take"));
    assert_eq!(read(&folder.join("Song B/Mix (2)")), b"a file");
    assert_eq!(read(&folder.join("Song B/Mix/take.wav")), b"a take");
}

/// A folder that was a disk of its own and is not there: none of its files
/// go to the Trash, however few they are.
#[tokio::test(flavor = "multi_thread")]
async fn a_disk_inside_the_folder_that_is_off_is_not_a_deletion() {
    let (a, _b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let state = state_file(&a, &w);
    let mut view = super::state::View::load(&state);
    view.seen.disks.insert("Song A/Audio".into(), 12345);
    view.save(&state).unwrap();
    std::fs::remove_file(folder.join("Song A/Audio/kick.wav")).unwrap();
    std::fs::remove_file(folder.join("Song B/notes.txt")).unwrap();
    for _ in 0..2 {
        let done = a.reconcile(&w).await.unwrap();
        let said = done.errors.join(" ");
        assert!(said.contains("is its disk connected"), "{done:?}");
    }
    assert!(!tree_hash(&a, "Studio/Songs/Song A/Audio/kick.wav").is_empty());
    assert!(tree_hash(&a, "Studio/Songs/Song B/notes.txt").is_empty());
}

/// `bytes` came to `b` whole, as `rel` and nothing else.
async fn whole_and_once(b: &Agent, rel: &str, bytes: &[u8]) {
    in_tree(b, rel, bytes).await;
    let h = drive_files::hash::of_bytes(bytes);
    assert_eq!(b.fetch_bytes(&h).await.unwrap(), bytes);
    let at: Vec<String> = tree::files(&b.files)
        .into_iter()
        .filter(|(_, e)| e.hash == h)
        .map(|(path, _)| path)
        .collect();
    assert_eq!(at, [rel]);
}

/// Moved in the app from a working copy to a folder no computer keeps,
/// before the node has it: this disk keeps the only copy until it was sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_out_of_the_copy_before_its_upload_is_still_sent() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let node = node_down(&a);
    std::fs::write(folder.join("Song B/take.wav"), b"a new take").unwrap();
    a.reconcile(&w).await.unwrap();
    let h = drive_files::hash::of_bytes(b"a new take");
    let id = |rel: &str| tree::resolve(&a.files, rel).flatten().unwrap().id;
    let take = id("Studio/Songs/Song B/take.wav");
    let mixes = tree::mkdir(&a.files, None, "Mixes").unwrap();
    assert_eq!(
        tree::move_all(&a.files, &[take], Some(mixes), &[])
            .unwrap()
            .len(),
        1
    );
    // The sender comes by before the pass, and after it.
    a.drain_pending(true).await;
    let done = a.reconcile(&w).await.unwrap();
    assert!(done.errors.is_empty(), "{done:?}");
    a.drain_pending(true).await;
    assert!(!folder.join("Song B/take.wav").exists());
    assert!(!on_node(&a, &h));
    let item = a.pending.get(&h).expect("still queued");
    assert_eq!(read(&item.in_place.unwrap().path), b"a new take");

    a.cfg.lock().unwrap().node = node;
    a.drain_pending(true).await;
    assert!(a.pending.list().is_empty(), "{:?}", a.pending.list());
    whole_and_once(&b, "Mixes/take.wav", b"a new take").await;
}

/// The same while its pieces are on their way.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_moved_out_of_the_copy_during_its_upload_arrives_whole() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let node = node_down(&a);
    let take: Vec<u8> = (0..(crate::stream::PIECE * 4 + 999))
        .map(|i| (i * 17 % 251) as u8)
        .collect();
    let h = drive_files::hash::of_bytes(&take);
    std::fs::write(folder.join("Song B/take.wav"), &take).unwrap();
    a.reconcile(&w).await.unwrap();
    let mixes = tree::mkdir(&a.files, None, "Mixes").unwrap();
    let id = tree::resolve(&a.files, "Studio/Songs/Song B/take.wav")
        .flatten()
        .unwrap()
        .id;
    a.cfg.lock().unwrap().node = node;
    let (_, done) = tokio::join!(a.drain_pending(true), async {
        tree::move_all(&a.files, &[id], Some(mixes), &[]).unwrap();
        a.reconcile(&w).await.unwrap()
    });
    assert!(done.errors.is_empty(), "{done:?}");
    a.drain_pending(true).await;
    assert!(on_node(&a, &h) && a.pending.list().is_empty());
    whole_and_once(&b, "Mixes/take.wav", &take).await;
}

/// Undo before this computer's next pass: nothing has moved on the disk.
/// Undo after it: the file comes back to where it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_out_of_the_copy_undone_leaves_one_file() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let node = node_down(&a);
    let file = folder.join("Song B/take.wav");
    std::fs::write(&file, b"a new take").unwrap();
    a.reconcile(&w).await.unwrap();
    let id = tree::resolve(&a.files, "Studio/Songs/Song B/take.wav")
        .flatten()
        .unwrap()
        .id;
    let mixes = tree::mkdir(&a.files, None, "Mixes").unwrap();

    let moved = tree::move_all(&a.files, &[id], Some(mixes), &[]).unwrap();
    a.drain_pending(true).await;
    tree::move_back(&a.files, &moved, &[]).unwrap();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!(done, crate::working::Reconciled::default());
    assert_eq!(read(&file), b"a new take");

    let moved = tree::move_all(&a.files, &[id], Some(mixes), &[]).unwrap();
    a.reconcile(&w).await.unwrap();
    assert!(!file.exists());
    tree::move_back(&a.files, &moved, &[]).unwrap();
    a.cfg.lock().unwrap().node = node;
    a.drain_pending(true).await;
    a.reconcile(&w).await.unwrap();
    assert_eq!(read(&file), b"a new take");
    assert!(a.pending.list().is_empty(), "{:?}", a.pending.list());
    whole_and_once(&b, "Studio/Songs/Song B/take.wav", b"a new take").await;
}

/// More than a few files moved out by a person: once the node has them they
/// are no deletion to ask about. Until then, and for those that are in the
/// Trash, it is asked.
#[tokio::test(flavor = "multi_thread")]
async fn many_files_moved_out_of_the_copy_are_not_held_back() {
    let (a, b, folder, _keep) = owned().await;
    let (w, _) = a.own("Studio/Songs").await.unwrap();
    let node = node_down(&a);
    record_takes(&folder, 0..50);
    a.reconcile(&w).await.unwrap();
    let id = |i: usize| {
        let e = tree::resolve(&a.files, &format!("Studio/Songs/{}", take(i)));
        e.flatten().unwrap().id
    };
    let mixes = tree::mkdir(&a.files, None, "Mixes").unwrap();
    let going: Vec<_> = (0..25).map(id).collect();
    let moved = tree::move_all(&a.files, &going, Some(mixes), &[]).unwrap();
    assert_eq!(moved.len(), 25);
    a.commit_files();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.trashed, done.held_back.count()), (0, 25), "{done:?}");
    assert_eq!(read(&folder.join(take(7))), b"take 7");

    a.cfg.lock().unwrap().node = node;
    a.drain_pending(true).await;
    for i in 25..50 {
        tree::trash(&a.files, id(i)).unwrap();
    }
    a.commit_files();
    let done = a.reconcile(&w).await.unwrap();
    assert_eq!((done.trashed, done.held_back.count()), (25, 25), "{done:?}");
    assert!(!folder.join(take(7)).exists());
    assert!(folder.join(take(30)).exists());
    for i in [0, 7, 24] {
        let name = format!("Mixes/take-{i:02}.wav");
        whole_and_once(&b, &name, format!("take {i}").as_bytes()).await;
    }
}
