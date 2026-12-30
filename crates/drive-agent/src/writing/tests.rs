use super::*;

use crate::agent::fetch_tests::config;

/// A device whose node refuses every connection, and its store.
async fn device(dir: &Path) -> (Arc<Agent>, Arc<Writing>) {
    let cfg = config("ws://127.0.0.1:1/sync");
    let a = Agent::start_with(dir, cfg, "Voyager", dir.join("state")).await;
    let a = Arc::new(a);
    let w = Writing::new(a.clone());
    (a, w)
}

/// A file of the tree with `bytes` in it, here.
async fn file(a: &Agent, name: &str, bytes: &[u8]) -> TreeID {
    let id = tree::create_file(&a.files, None, name).unwrap();
    let src = a.dir.join("src");
    std::fs::write(&src, bytes).unwrap();
    let (h, size) = a.write_back(id, &src).await.unwrap();
    tree::set_content(&a.files, id, size, &h).unwrap();
    a.commit_files();
    id
}

fn entry(a: &Agent, id: TreeID) -> Entry {
    tree::entry(&a.files, id).unwrap()
}

/// Opened as a program does that changes a file in place.
fn open(a: &Agent, w: &Writing, id: TreeID) -> Arc<Scratch> {
    let e = entry(a, id);
    let from = a.cache_path(&e.hash).ok();
    w.open(
        &e,
        from.as_deref().map_or(Start::Nothing, Start::Copy),
        None,
        true,
    )
    .unwrap()
}

/// Every file of the tree with what is in it, from this disk.
fn all(a: &Agent) -> Vec<(String, String)> {
    let mut all: Vec<_> = tree::files(&a.files)
        .into_iter()
        .map(|(path, e)| {
            let bytes = std::fs::read(a.cache_path(&e.hash).unwrap()).unwrap();
            (path, String::from_utf8(bytes).unwrap())
        })
        .collect();
    all.sort();
    all
}

fn at(path: &str, text: &str) -> (String, String) {
    (path.to_string(), text.to_string())
}

fn scratches(a: &Agent) -> usize {
    std::fs::read_dir(a.dir.join("scratch"))
        .unwrap()
        .flatten()
        .filter(|f| f.file_name().to_string_lossy().starts_with("w-"))
        .count()
}

fn no_room() -> std::io::Error {
    std::io::Error::from_raw_os_error(libc::ENOSPC)
}

/// Two programs with one file open: neither's writes undo the other's.
#[tokio::test(flavor = "multi_thread")]
async fn two_programs_write_the_same_file() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "take.txt", b"aaaa").await;
    let (one, two) = (open(&a, &w, id), open(&a, &w, id));
    one.write_at(b"X", 0).unwrap();
    two.write_at(b"Y", 3).unwrap();
    w.clone().publish(two.clone()).await.unwrap();
    drop(two);
    w.clone().publish(one.clone()).await.unwrap();
    drop(one);
    assert_eq!(all(&a), [at("take.txt", "XaaY")]);
}

/// A version from another computer arrives while a program has the file
/// open: both are there afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_version_that_arrives_while_the_file_is_open_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "mix.rpp", b"first").await;
    let s = open(&a, &w, id);
    // (Not what the program shows once it is there, before it writes.)
    let other = file(&a, "other", b"from the laptop").await;
    let e = entry(&a, other);
    tree::set_content(&a.files, id, e.size, &e.hash).unwrap();
    tree::trash(&a.files, other).unwrap();
    assert!(!s.shows(&entry(&a, id)));

    s.write_at(b"mine!", 0).unwrap();
    assert!(s.shows(&entry(&a, id)));
    w.clone().publish(s.clone()).await.unwrap();
    let now = all(&a);
    let live: Vec<_> = now
        .iter()
        .filter(|(p, _)| !p.starts_with("Trash"))
        .collect();
    assert_eq!(live.len(), 2, "{now:?}");
    assert!(now.contains(&at("mix.rpp", "mine!")));
    assert!(live.iter().any(|(_, t)| t == "from the laptop"));

    // Its next save is over its own version: no more copies.
    s.write_at(b"mine2", 0).unwrap();
    w.clone().publish(s).await.unwrap();
    assert_eq!(all(&a).len(), now.len());
}

/// A program that reads a file, closes it, and saves it whole later does not
/// know of the version that arrived in between.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_written_whole_knows_the_version_that_was_read() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "words.txt", b"first").await;
    w.opened(id, None, &entry(&a, id).hash);
    let save = async |text: &[u8]| {
        let s = w.open(&entry(&a, id), Start::Whole, None, true).unwrap();
        s.write_at(text, 0).unwrap();
        w.clone().publish(s).await.unwrap();
    };
    save(b"edited").await;
    save(b"edited again").await;
    assert_eq!(all(&a), [at("words.txt", "edited again")]);

    let other = file(&a, "other", b"elsewhere").await;
    let e = entry(&a, other);
    tree::set_content(&a.files, id, e.size, &e.hash).unwrap();
    tree::trash(&a.files, other).unwrap();
    save(b"edited a third time").await;
    let now = all(&a);
    assert!(now.contains(&at("words.txt", "edited a third time")));
    let copies = |t: &str| {
        now.iter()
            .filter(|(p, x)| x == t && !p.starts_with("Trash"))
            .count()
    };
    assert_eq!(copies("elsewhere"), 1, "{now:?}");
}

/// The disk is full in the middle of a save: the version that was there
/// stays, the program is told, and nothing half-written takes its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_that_does_not_fit_leaves_the_version_that_was_there() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "mix.rpp", b"the good one").await;
    let s = w.open(&entry(&a, id), Start::Whole, None, true).unwrap();
    s.write_at(b"half", 0).unwrap();
    s.touch();
    assert_eq!(s.wrote(4, 8, Err(no_room())), Err(libc::ENOSPC));
    let told = w.clone().publish(s.clone()).await;
    assert_eq!(told, Err(libc::ENOSPC));
    assert_eq!(all(&a), [at("mix.rpp", "the good one")]);

    // There is room again and the program goes on where it was.
    s.write_at(b" and half", 4).unwrap();
    w.clone().publish(s.clone()).await.unwrap();
    assert_eq!(all(&a), [at("mix.rpp", "half and half")]);

    // Once more, and this time the program gives up: what it got down is
    // beside the file.
    s.touch();
    assert!(s.wrote(20, 30, Err(no_room())).is_err());
    assert!(w.clone().publish(s.clone()).await.is_err());
    drop(s);
    // (The earlier publish lets go of it a moment later.)
    for _ in 0..100 {
        w.try_late().await;
        if all(&a).len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let now = all(&a);
    assert_eq!(now.len(), 2, "{now:?}");
    assert!(now.contains(&at("mix.rpp", "half and half")));
    assert!(now.iter().any(|(p, _)| p.contains("(recovered ")));
}

/// A recording the disk had no room for is there as far as it got.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_that_does_not_fit_is_there_as_far_as_it_got() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = tree::create_file(&a.files, None, "take.wav").unwrap();
    let s = w.open(&entry(&a, id), Start::Whole, None, true).unwrap();
    s.write_at(b"an hour", 0).unwrap();
    s.touch();
    assert!(s.wrote(7, 9, Err(no_room())).is_err());
    w.clone().publish(s).await.unwrap();
    assert_eq!(all(&a), [at("take.wav", "an hour")]);
}

/// The power goes while files are being written: at the next start each is
/// back, and only what is new is.
#[tokio::test(flavor = "multi_thread")]
async fn what_was_being_written_when_the_power_went_is_back() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let read = file(&a, "only read.txt", b"unchanged").await;
    let changed = file(&a, "mix.rpp", b"first").await;
    let new = tree::create_file(&a.files, None, "take.wav").unwrap();
    let empty = tree::create_file(&a.files, None, "nothing yet").unwrap();
    a.commit_files();
    let (r, c, n) = (
        open(&a, &w, read),
        open(&a, &w, changed),
        w.open(&entry(&a, new), Start::Whole, None, true).unwrap(),
    );
    let z = w.open(&entry(&a, empty), Start::Whole, None, true).unwrap();
    c.write_at(b"second", 0).unwrap();
    n.write_at(b"a take", 0).unwrap();
    c.sync().unwrap();
    // One of a file the tree lost with the power.
    let lost = Left {
        id: TreeID::new(77, 7),
        base: String::new(),
        folder: None,
        name: "lost - take.wav".into(),
    };
    std::fs::write(a.dir.join("scratch").join(lost.file_name(1, 9)), b"lost").unwrap();
    // Nothing is let go in order.
    std::mem::forget((r, c, n, z));
    a.drive.save_now().await.unwrap();

    // The same folder, the next time. (The first one's lock is still held:
    // it does not take a running mount's files.)
    let again = Writing::new(a.clone());
    assert!(again.left().is_empty());
    let left = w.left();
    assert_eq!(left.len(), 5);
    assert_eq!(again.recover(left).await, 3);
    let now = all_with_empty(&a);
    let date = conflicts::date(drive_files::now_ms());
    assert_eq!(
        now,
        [
            at(&format!("lost - take (recovered {date}).wav"), "lost"),
            at(&format!("mix (recovered {date}).rpp"), "second"),
            at("mix.rpp", "first"),
            at("nothing yet", ""),
            at("only read.txt", "unchanged"),
            at("take.wav", "a take"),
        ]
    );
    assert_eq!(scratches(&a), 0);
}

fn all_with_empty(a: &Agent) -> Vec<(String, String)> {
    let mut out: Vec<_> = tree::files(&a.files)
        .into_iter()
        .map(|(p, e)| {
            let bytes = a
                .cache_path(&e.hash)
                .ok()
                .and_then(|p| std::fs::read(p).ok());
            (p, String::from_utf8(bytes.unwrap_or_default()).unwrap())
        })
        .collect();
    out.sort();
    out
}

/// A stop between "the bytes are kept" and "the scratch file is gone" does
/// not give the file a twin, however often it happens.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_in_the_tree_already_does_not_come_back_twice() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "mix.rpp", b"first").await;
    let s = open(&a, &w, id);
    let copy = a.dir.join("copy");
    s.write_at(b"second", 0).unwrap();
    std::fs::copy(&s.path, &copy).unwrap();
    w.clone().publish(s.clone()).await.unwrap();
    let left = vec![s.path.clone()];
    assert_eq!(w.recover(left.clone()).await, 0);
    assert_eq!(all(&a), [at("mix.rpp", "second")]);

    // One put beside the file, twice.
    s.write_at(b"third!", 0).unwrap();
    std::fs::write(&copy, b"third!").unwrap();
    for _ in 0..2 {
        std::fs::copy(&copy, &left[0]).unwrap();
        w.recover(left.clone()).await;
    }
    assert_eq!(all(&a).len(), 2);
}

/// Another computer throws the file away while it is open here.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_thrown_away_elsewhere_while_open_is_back_with_its_save() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "mix.rpp", b"first").await;
    let s = open(&a, &w, id);
    s.write_at(b"second", 0).unwrap();
    tree::trash(&a.files, id).unwrap();
    w.clone().publish(s.clone()).await.unwrap();
    assert_eq!(all(&a), [at("mix.rpp", "second")]);

    // Removed here, by name, with the file open: as on any disk.
    tree::trash(&a.files, id).unwrap();
    s.unlinked();
    s.write_at(b"third!", 0).unwrap();
    w.clone().publish(s).await.unwrap();
    assert_eq!(all(&a), [at("Trash/mix.rpp", "third!")]);
}

/// A save by renaming a new file over the old one, with the new one still
/// open: what is written next is the old name's.
#[tokio::test(flavor = "multi_thread")]
async fn files_that_change_places_keep_their_writers() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let old = file(&a, "mix.rpp", b"first").await;
    let tmp = tree::create_file(&a.files, None, "tmp").unwrap();
    let s = w.open(&entry(&a, tmp), Start::Whole, None, true).unwrap();
    s.write_at(b"second", 0).unwrap();
    w.replace(old, tmp, || {
        a.replace_file(old, tmp, None).map_err(|_| libc::EIO)
    })
    .unwrap();
    assert!(w.of(tmp).is_none());
    assert!(Arc::ptr_eq(&w.of(old).unwrap(), &s));
    w.clone().publish(s).await.unwrap();
    let now = all_with_empty(&a);
    assert!(now.contains(&at("mix.rpp", "second")), "{now:?}");
    assert_eq!(live(&a).len(), 1);
}

/// The scratch file goes once the tree is saved, not before.
#[tokio::test(flavor = "multi_thread")]
async fn a_scratch_file_goes_after_the_tree_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = tree::create_file(&a.files, None, "take.wav").unwrap();
    let s = w.open(&entry(&a, id), Start::Whole, None, true).unwrap();
    s.write_at(b"a take", 0).unwrap();
    w.clone().publish(s.clone()).await.unwrap();
    drop(s);
    assert_eq!(scratches(&a), 1, "the tree may not be on the disk yet");
    let mut left = 1;
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        left = scratches(&a);
        if left == 0 {
            break;
        }
    }
    assert_eq!(left, 0);
}

#[test]
fn a_scratch_files_name_says_what_it_is_for() {
    let left = Left {
        id: TreeID::new(u64::MAX, i32::MAX),
        base: "0123456789abcdef".into(),
        folder: Some(TreeID::new(u64::MAX - 1, 3)),
        name: "Take - 2 (é).wav".into(),
    };
    let name = left.file_name(i64::from(i32::MAX) * 1000, 12345);
    assert_eq!(Left::of(Path::new(&name)).unwrap(), left);

    let top = Left {
        base: String::new(),
        folder: None,
        ..left.clone()
    };
    assert_eq!(Left::of(Path::new(&top.file_name(1, 1))).unwrap(), top);

    // The longest name a disk takes keeps its end.
    let long = Left {
        name: format!("{}.wav", "é".repeat(125)),
        ..left
    };
    let name = long.file_name(i64::MAX, u64::MAX);
    assert!(name.len() <= 255);
    let back = Left::of(Path::new(&name)).unwrap();
    assert!(back.name.ends_with("é.wav"));
    // Of an earlier Drive, and nothing of ours.
    assert_eq!(Left::of(Path::new("5_12-3")), None);
    assert_eq!(Left::of(Path::new("lock")), None);
}

/// Opened to write and closed again without a word: a file another computer
/// is still sending does not become an empty one.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_with_no_bytes_yet_is_not_made_empty_by_looking() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = tree::create_file(&a.files, None, "take.wav").unwrap();
    let s = open(&a, &w, id);
    w.clone().publish(s.clone()).await.unwrap();
    assert_eq!(entry(&a, id).hash, "");
    drop(s);
    // A new empty file is one.
    let s = w.open(&entry(&a, id), Start::Whole, None, true).unwrap();
    w.clone().publish(s).await.unwrap();
    assert_eq!(entry(&a, id).hash, drive_files::hash::of_bytes(b""));
}

/// Another file's bytes become what `id` has, as when a version from another
/// computer arrives.
async fn arrives(a: &Agent, id: TreeID, text: &str) {
    let src = a.dir.join("arrives");
    std::fs::write(&src, text).unwrap();
    let (h, size) = a.write_back(id, &src).await.unwrap();
    tree::set_content(&a.files, id, size, &h).unwrap();
    a.commit_files();
}

fn live(a: &Agent) -> Vec<(String, String)> {
    let mut all = all_with_empty(a);
    all.retain(|(p, _)| !p.starts_with("Trash"));
    all
}

/// A newer version arrived after a save here: who opens the file to write
/// next goes on with that one, not with the one saved here.
#[tokio::test(flavor = "multi_thread")]
async fn who_opens_a_file_after_a_newer_version_came_gets_that_one() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "log.txt", b"first").await;
    let s = open(&a, &w, id);
    s.write_at(b"here!", 0).unwrap();
    w.clone().publish(s.clone()).await.unwrap();
    arrives(&a, id, "a longer one from the laptop").await;

    // While a program still writes the old one, it is the same file to all.
    assert!(Arc::ptr_eq(&open(&a, &w, id), &s));
    let e = entry(&a, id);
    let from = a.cache_path(&e.hash).unwrap();
    let next = w.open(&e, Start::Copy(&from), None, false).unwrap();
    assert!(!Arc::ptr_eq(&next, &s));
    let len = next.len().unwrap();
    next.write_at(b"+", len).unwrap();
    w.clone().publish(next).await.unwrap();
    assert_eq!(live(&a), [at("log.txt", "a longer one from the laptop+")]);
}

/// A backup that reads the newer version does not make an editor know it.
#[tokio::test(flavor = "multi_thread")]
async fn what_one_program_read_another_does_not_know() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "words.txt", b"first").await;
    let (editor, backup) = (Some(10), Some(20));
    w.opened(id, editor, &entry(&a, id).hash);
    arrives(&a, id, "from the laptop").await;
    w.opened(id, backup, &entry(&a, id).hash);

    // The editor empties the file, then writes it: how nano saves.
    let e = entry(&a, id);
    let from = a.cache_path(&e.hash).unwrap();
    let s = w.open(&e, Start::Copy(&from), editor, false).unwrap();
    s.set_len(0).unwrap();
    s.write_at(b"edited", 0).unwrap();
    w.clone().publish(s).await.unwrap();
    let now = live(&a);
    assert_eq!(now.len(), 2, "{now:?}");
    assert!(now.contains(&at("words.txt", "edited")));
    assert!(now.iter().any(|(_, t)| t == "from the laptop"));
}

/// A file made here has a whole version once it was saved: a later save the
/// disk has no room for does not take its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_made_here_keeps_its_whole_version_too() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = tree::create_file(&a.files, None, "mix.rpp").unwrap();
    let s = w.open(&entry(&a, id), Start::Whole, None, false).unwrap();
    s.write_at(b"the good one", 0).unwrap();
    w.clone().publish(s.clone()).await.unwrap();
    s.set_len(0).unwrap();
    s.write_at(b"half", 0).unwrap();
    s.touch();
    assert!(s.wrote(4, 12, Err(no_room())).is_err());
    assert_eq!(w.clone().publish(s).await, Err(libc::ENOSPC));
    assert_eq!(live(&a), [at("mix.rpp", "the good one")]);
}

/// The process ends before the tree was ever saved: the bytes stay.
#[tokio::test(flavor = "multi_thread")]
async fn a_scratch_file_stays_when_the_tree_was_never_saved() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "mix.rpp", b"first").await;
    let s = open(&a, &w, id);
    s.write_at(b"second", 0).unwrap();
    assert!(w.publish_once(&s).await.unwrap());
    let path = s.path.clone();
    drop(s);
    assert_eq!(std::fs::read(path).unwrap(), b"second");

    // One nothing was written to goes.
    let s = open(&a, &w, id);
    let path = s.path.clone();
    drop(s);
    assert!(!path.exists());
}

/// A save that did not fit is put beside the file while the program saves
/// again: the second one is a save of its own, from the whole version.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_during_the_rescue_of_the_one_before_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "mix.rpp", b"the good one").await;
    let s = open(&a, &w, id);
    s.write_at(b"half", 0).unwrap();
    s.touch();
    assert!(s.wrote(4, 12, Err(no_room())).is_err());
    // Somebody has it: it is not taken away.
    assert!(!{
        let other = s.clone();
        let gone = w.let_go(&s);
        drop(other);
        gone
    });
    assert!(w.let_go(&s));
    let again = open(&a, &w, id);
    assert!(!Arc::ptr_eq(&again, &s));
    assert_eq!(std::fs::read(&again.path).unwrap(), b"the good one");
    again.write_at(b"the next one", 0).unwrap();
    lock(&w.late).push(s);
    assert_eq!(w.try_late().await, 0);
    w.clone().publish(again).await.unwrap();
    let now = live(&a);
    assert_eq!(now.len(), 2, "{now:?}");
    assert!(now.contains(&at("mix.rpp", "the next one")));
}

/// A new file is still being kept when it is renamed over the old one: the
/// name gets it, and nothing else appears.
#[tokio::test(flavor = "multi_thread")]
async fn a_publish_that_ends_after_a_rename_goes_to_the_name() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let old = file(&a, "mix.rpp", b"first").await;
    let tmp = tree::create_file(&a.files, None, "tmp").unwrap();
    let s = w.open(&entry(&a, tmp), Start::Whole, None, false).unwrap();
    s.write_at(b"second", 0).unwrap();
    // The first half of a publish, the rename, the second half.
    let (hash, size) = w.keep(tmp, &s.path).await.unwrap();
    let upto = lock(&s.now).writes;
    w.replace(old, tmp, || {
        a.replace_file(old, tmp, None).map_err(|_| libc::EIO)
    })
    .unwrap();
    w.record(&s, &hash, size, upto).unwrap();
    assert_eq!(live(&a), [at("mix.rpp", "second")]);
}

/// The power goes just after a save by rename: what is in the tree under
/// the other name does not come back a second time, at the top.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_by_rename_does_not_come_back_after_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let songs = tree::mkdir(&a.files, None, "Songs").unwrap();
    let old = file(&a, "mix.rpp", b"first").await;
    tree::rename(&a.files, old, Some(songs), "mix.rpp").unwrap();
    let tmp = tree::create_file(&a.files, Some(songs), "tmp").unwrap();
    let s = w.open(&entry(&a, tmp), Start::Whole, None, false).unwrap();
    s.write_at(b"second", 0).unwrap();
    let copy = a.dir.join("copy");
    std::fs::copy(&s.path, &copy).unwrap();
    w.clone().publish(s.clone()).await.unwrap();
    w.replace(old, tmp, || {
        a.replace_file(old, tmp, None).map_err(|_| libc::EIO)
    })
    .unwrap();
    assert_eq!(w.recover(vec![s.path.clone()]).await, 0);
    assert_eq!(live(&a), [at("Songs/mix.rpp", "second")]);

    // Bytes the tree does not have come back beside it, not at the top.
    std::fs::write(&s.path, b"third!").unwrap();
    assert_eq!(w.recover(vec![s.path.clone()]).await, 1);
    let now = live(&a);
    assert_eq!(now.len(), 2, "{now:?}");
    assert!(now.iter().all(|(p, _)| p.starts_with("Songs/")), "{now:?}");
}

/// Several writes did not fit; all of it written later is a whole file.
#[tokio::test(flavor = "multi_thread")]
async fn what_did_not_fit_can_be_written_in_parts_later() {
    let dir = tempfile::tempdir().unwrap();
    let (a, w) = device(dir.path()).await;
    let id = file(&a, "mix.rpp", b"first").await;
    let s = open(&a, &w, id);
    for (from, to) in [(0, 4), (4, 8)] {
        s.touch();
        assert!(s.wrote(from, to, Err(no_room())).is_err());
    }
    s.write_at(b"abcd", 0).unwrap();
    assert_eq!(w.clone().publish(s.clone()).await, Err(libc::ENOSPC));
    s.write_at(b"efgh", 4).unwrap();
    w.clone().publish(s).await.unwrap();
    assert_eq!(live(&a), [at("mix.rpp", "abcdefgh")]);
}
