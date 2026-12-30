//! A folder asked for from the app: what is refused, and that it ends as
//! `drive adopt` and `drive own` leave one, with every file on disk as it
//! was.

use std::sync::Arc;

use drive_proto::{Browse, Browsed};

use super::*;
use crate::adopt::tests::{device, node, snapshot, songs};

fn had(folder: &str, what: What) -> Had {
    Had {
        folder: folder.into(),
        what,
    }
}

/// What an app sends for `folder`: named from the system's root.
fn ask(folder: &Path, at: &str) -> Browse {
    let real = folder.canonicalize().unwrap();
    Browse::Keep {
        root: "/".into(),
        path: real.strip_prefix("/").unwrap().to_string_lossy().into(),
        at: at.into(),
    }
}

/// Where this device's folders and the tree's files are, without the ids
/// that are never the same twice.
fn state(a: &Agent, disk: &Path) -> Vec<String> {
    let disk = disk.canonicalize().unwrap();
    let on_disk = |p: &Path| p.strip_prefix(&disk).unwrap().display().to_string();
    let mut said: Vec<String> = a
        .my_locations()
        .iter()
        .map(|l| format!("location {} at {}", l.name, on_disk(Path::new(&l.path))))
        .collect();
    said.extend(a.adoptions().iter().map(|x| format!("adopted {}", x.at)));
    for w in working::working_copies(&a.space) {
        let root = tree::parse_id(&w.root).unwrap();
        said.push(format!(
            "{} keeps {} in {}",
            w.device,
            tree::path_of(&a.files, root),
            on_disk(&a.working_folder(&w).unwrap())
        ));
    }
    let files = tree::files(&a.files);
    said.extend(
        files
            .iter()
            .map(|(path, e)| format!("{path} {} {}", e.size, e.hash)),
    );
    said
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_asked_for_ends_as_adopting_and_owning_it_does_and_is_done_once() {
    // By command.
    let (url, _node) = node().await;
    let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let by_command = device(&url, dir.path(), "studio", "Studio PC").await;
    let folder = songs(disk.path());
    by_command.adopt(&folder, "Studio/Songs").await.unwrap();
    by_command.own("Studio/Songs").await.unwrap();
    let wanted = state(&by_command, disk.path());

    // From the app.
    let (url, _node) = node().await;
    let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = device(&url, dir.path(), "studio", "Studio PC").await;
    let folder = songs(disk.path());
    let before = snapshot(&folder);
    let indexing = tokio::sync::Mutex::new(());
    let (fresh, mut indexed) = mpsc::unbounded_channel();
    let answer = Ok(Browsed::Key("Studio/Songs".into()));
    let asked = ask(&folder, "/Studio/Songs/");
    assert_eq!(a.answer_browse(asked.clone()).await, answer);
    // Asked again before it began: once is enough, at that place only.
    assert_eq!(a.answer_browse(asked.clone()).await, answer);
    assert!(a.answer_browse(ask(&folder, "Songs")).await.is_err());
    assert!(
        a.answer_browse(ask(&folder.join("Song A"), "Song A"))
            .await
            .is_err()
    );

    run(&a, &indexing, &fresh).await;
    assert_eq!(state(&a, disk.path()), wanted);
    assert_eq!(snapshot(&folder), before, "a file on disk was touched");
    assert_eq!(indexed.try_recv().unwrap(), a.my_locations()[0].id);
    assert_eq!(a.left_to_send("Studio/Songs").await, Some((0, 0)));

    // And later: the same answer, and nothing left to do.
    assert_eq!(a.answer_browse(asked).await, answer);
    run(&a, &indexing, &fresh).await;
    assert!(indexed.try_recv().is_err());
    assert_eq!(state(&a, disk.path()), wanted);
    let why = a.answer_browse(ask(&folder, "Songs")).await.unwrap_err();
    assert!(why.contains("already, at Studio/Songs"), "{why}");

    std::fs::write(folder.join("Song B/new.txt"), b"four").unwrap();
    assert_eq!(a.left_to_send("Studio/Songs").await, Some((1, 4)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_adopted_there_already_is_owned() {
    let (url, _node) = node().await;
    let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = device(&url, dir.path(), "studio", "Studio PC").await;
    let folder = songs(disk.path());
    // Inside a location, as an adopted folder may be.
    a.add_location("Disk", disk.path()).unwrap();
    a.adopt(&folder, "Studio/Songs").await.unwrap();

    let why = a.answer_browse(ask(&folder, "Songs")).await.unwrap_err();
    assert!(why.contains("already, at Studio/Songs"), "{why}");
    a.answer_browse(ask(&folder, "Studio/Songs")).await.unwrap();
    let (fresh, mut indexed) = mpsc::unbounded_channel();
    run(&a, &tokio::sync::Mutex::new(()), &fresh).await;
    assert!(a.adoptions().is_empty());
    assert_eq!(a.my_working_copies().len(), 1);
    assert!(indexed.try_recv().is_err(), "no new location to index");
}

/// Why `folder` is not taken in at `at`; nothing may have been written.
async fn refused(a: &Arc<Agent>, folder: &Path, at: &str) -> String {
    let has = || {
        (
            a.my_locations().len(),
            a.adoptions().len(),
            a.my_working_copies().len(),
            tree::children(&a.files, None).len(),
        )
    };
    let before = has();
    let why = a.answer_browse(ask(folder, at)).await.unwrap_err();
    assert!(a.keeping.begin().is_none(), "{why}");
    assert_eq!(has(), before, "{why}");
    why
}

#[tokio::test(flavor = "multi_thread")]
async fn what_drive_has_already_and_what_is_no_folder_of_a_persons_is_refused() {
    let (url, _node) = node().await;
    let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = device(&url, dir.path(), "studio", "Studio PC").await;
    let folder = songs(disk.path());
    let free = disk.path().join("Free");
    let nas = disk.path().join("nas/drive");
    std::fs::create_dir_all(&free).unwrap();
    std::fs::create_dir_all(&nas).unwrap();
    space::add_storage(
        &a.space,
        &space::Storage {
            id: "nas".into(),
            name: "Shelf".into(),
            scheme: "fs".into(),
            location: nas.to_string_lossy().into(),
            device: "studio".into(),
            added: 1,
        },
    )
    .unwrap();
    a.add_location("Songs", &folder).unwrap();
    let top = tree::mkdir(&a.files, None, "Taken").unwrap();
    tree::create_file(&a.files, Some(top), "notes.txt").unwrap();
    a.commit_files();
    a.commit_space();

    for (folder, at, why) in [
        (folder.join("Song A"), "A", "is inside the location Songs"),
        (disk.path().join("ProjectDrive"), "A", "holds the location"),
        (nas.clone(), "A", "is the storage Shelf's folder"),
        (nas.join(".."), "A", "holds the storage Shelf"),
        (free.clone(), "Taken", "has Taken already"),
        (free.clone(), "Taken/notes.txt/A", "is a file in the Drive"),
        (free.clone(), "Trash/A", "Drive's own"),
        (free.clone(), "", "a logical path is needed"),
        (dir.path().to_path_buf(), "A", "not shown"),
        (PathBuf::from("/"), "A", "whole disk or home folder"),
        (folder.join("Song B/notes.txt"), "A", "not a folder"),
    ] {
        let said = refused(&a, &folder, at).await;
        assert!(said.contains(why), "{}: {said}", folder.display());
    }

    // A folder that is a location by itself may be taken in: then nothing
    // in it or above it can be.
    a.answer_browse(ask(&folder, "Songs")).await.unwrap();
    let (fresh, _) = mpsc::unbounded_channel();
    run(&a, &tokio::sync::Mutex::new(()), &fresh).await;
    let said = refused(&a, &folder.join("Song A"), "A").await;
    assert!(said.contains("in the Drive at Songs"), "{said}");
    // Nor another folder in its place in the Drive: it would be copied in.
    let said = refused(&a, &free, "Songs/Free").await;
    assert!(said.contains("on Studio PC's disk"), "{said}");
}

#[test]
fn the_home_folder_a_disk_and_the_systems_folders_are_never_kept() {
    let rules = Rules {
        roots: vec!["/".into(), "/home/ada".into(), "/mnt/disk".into()],
        deny: vec!["/home/ada/.local/share/drive-agent".into()],
        closed: false,
    };
    let home = Path::new("/home/ada");
    let why = |p: &str| never_kept(Path::new(p), &rules, Some(home));
    for whole in ["/", "/home", "/home/ada", "/mnt", "/mnt/disk"] {
        assert!(why(whole).unwrap().contains("whole disk"), "{whole}");
    }
    for system in ["/etc", "/usr/share/sounds", "/var/lib"] {
        assert!(why(system).unwrap().contains("system"), "{system}");
    }
    assert!(why("/home/ada/.local").unwrap().contains("Drive's own"));
    assert_eq!(why("/home/ada/Songs"), None);
    assert_eq!(why("/mnt/disk/Songs"), None);
}

#[test]
fn only_a_folder_apart_from_the_others_is_taken_in() {
    let all = [
        had("/d/Songs", What::Kept("Songs".into())),
        had("/d/Old", What::Adopted("Archive/Old".into())),
        had("/d", What::Location("Disk".into())),
        had("/e/Loops", What::Location("Loops".into())),
    ];
    let left = |folder: &str, at: &str| left_to_do(Path::new(folder), at, &all);
    assert_eq!(left("/d/Songs", "Songs"), Ok(Left::Nothing));
    assert!(left("/d/Songs", "Elsewhere").is_err());
    assert_eq!(left("/d/Old", "Archive/Old"), Ok(Left::Own));
    assert!(left("/d/Old", "Old").is_err());
    assert_eq!(left("/e/Loops", "Loops"), Ok(Left::AdoptAndOwn));
    assert!(left("/e/Loops/Drums", "Drums").is_err());
    assert!(left("/e", "E").is_err());
    // A name that only starts the same is another folder.
    assert_eq!(left("/e/Loops 2", "Loops 2"), Ok(Left::AdoptAndOwn));
}
