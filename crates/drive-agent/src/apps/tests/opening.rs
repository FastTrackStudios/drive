//! What an app is told of a file it opens: what Drive knows it as
//! (drive#275), how the fetch goes (drive#274), and the real file when it
//! is on this disk (drive#271).

use std::io::{BufRead, Write};

use drive_local::{Client, Step};

use super::*;

/// Blocking client work beside the async world.
async fn app<T: Send + 'static>(dir: &Path, f: impl FnOnce(Client) -> T + Send + 'static) -> T {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || f(Client::connect_in(&dir, "studio").unwrap()))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_opened_file_carries_the_key_its_tags_are_under() {
    let w = world().await;
    let lyrics = b"verse 2".to_vec();
    let src = w.b.disk.path().join("lyrics.txt");
    std::fs::write(&src, &lyrics).unwrap();
    let songs = tree::mkdir(&w.b.a.files, None, "Songs").unwrap();
    let id = tree::create_file(&w.b.a.files, Some(songs), "lyrics.txt").unwrap();
    let (h, size) = w.b.a.write_back(id, &src).await.unwrap();
    tree::set_content(&w.b.a.files, id, size, &h).unwrap();
    w.b.a.commit_files();
    serve(w.b.apps.clone()).await.unwrap();
    let sampled = drive_files::hash::sampled(&w.v.disk.path().join("Kits/kick.wav")).unwrap();
    let mine = src.display().to_string();
    let mine_key = format!("content:{}", drive_files::hash::sampled(&src).unwrap());

    app(w.b.dir.path(), move |c| {
        assert_eq!(c.agent().name, "Battleship");
        assert!(c.can(drive_local::proto::can::ANSWERS_ALL));
        let tid = tree::id_string(id);
        for t in ["drive:Songs/lyrics.txt".to_string(), format!("file:{tid}")] {
            let f = c.open(&t).unwrap();
            assert_eq!(f.id.as_deref(), Some(tid.as_str()), "{t}");
            assert_eq!(f.key, Some(format!("file:{tid}")), "{t}");
            assert_eq!(f.drive_path.as_deref(), Some("Songs/lyrics.txt"), "{t}");
            assert_eq!(f.name, "lyrics.txt", "{t}");
        }
        // Another computer's file: its content, the same as `drive tag ls
        // Scratch:Kits/kick.wav` reads from the index.
        for t in [
            "Scratch:Kits/kick.wav".to_string(),
            format!("content:{sampled}"),
        ] {
            let f = c.open(&t).unwrap();
            assert_eq!(f.key, Some(format!("content:{sampled}")), "{t}");
            assert_eq!(f.id, None, "{t}");
        }
        assert_eq!(c.open("Scratch:Kits/kick.wav").unwrap().name, "kick.wav");
        // A file of this disk outside every location.
        let f = c.open(&mine).unwrap();
        assert_eq!((f.key, f.name.as_str()), (Some(mine_key), "lyrics.txt"));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_drive_file_in_a_working_copy_here_is_the_real_file() {
    let w = world().await;
    let song = w.v.disk.path().join("Songs");
    std::fs::create_dir_all(&song).unwrap();
    std::fs::write(song.join("take.wav"), pattern(300_000, 4)).unwrap();
    w.v.a.adopt(&song, "Studio/Songs").await.unwrap();
    let real = std::fs::canonicalize(song.join("take.wav")).unwrap();

    // Adopted: in no tree, but the real file all the same.
    let f =
        w.v.apps
            .open_for(
                1,
                "drive:Studio/Songs/take.wav",
                &OpenOptions::new(),
                "open",
                &nothing,
            )
            .await
            .unwrap();
    assert_eq!((f.how, &f.path), (How::Local, &real));
    assert_eq!(f.drive_path.as_deref(), Some("Studio/Songs/take.wav"));

    // The Drive's own, with the folder as its working copy: still the file
    // on disk, now with an id; the same file by its path on disk is too.
    let (_, done) = w.v.a.own("Studio/Songs").await.unwrap();
    assert_eq!(done.errors, Vec::<String>::new());
    let by_disk = real.display().to_string();
    let mut ids = Vec::new();
    for t in ["drive:Studio/Songs/take.wav", &by_disk] {
        let f =
            w.v.apps
                .open_for(1, t, &OpenOptions::new(), "open", &nothing)
                .await
                .unwrap();
        assert_eq!((f.how, &f.path), (How::Local, &real), "{t}");
        assert_eq!(
            f.drive_path.as_deref(),
            Some("Studio/Songs/take.wav"),
            "{t}"
        );
        ids.push(f.id.expect("a tree file"));
    }
    assert_eq!(ids[0], ids[1]);
    assert_eq!(w.v.apps.cache.stats().0, 0, "nothing copied");
    let h = blake3::hash(&pattern(300_000, 4)).to_hex().to_string();
    assert!(!w.v.a.is_cached(&h), "nothing copied into the tree's cache");
}

/// A newer app's request to this agent: an answer, not silence.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_request_the_agent_does_not_know_is_answered() {
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    let sock = w.b.dir.path().join(drive_local::SOCKET);
    tokio::task::spawn_blocking(move || {
        let s = std::os::unix::net::UnixStream::connect(sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut w = s.try_clone().unwrap();
        let mut lines = std::io::BufReader::new(s).lines();
        writeln!(w, r#"{{"id":1,"op":"hello","app":"new"}}"#).unwrap();
        assert!(lines.next().unwrap().unwrap().contains("Battleship"));
        writeln!(w, r#"{{"id":7,"op":"teleport","target":"drive:a"}}"#).unwrap();
        let line = lines.next().unwrap().expect("an answer within a second");
        assert_eq!(
            line,
            format!(
                r#"{{"id":7,"err":"{}"}}"#,
                drive_local::proto::UNKNOWN_REQUEST
            )
        );
        // No id to answer to: the connection goes on all the same.
        writeln!(w, "nonsense").unwrap();
        writeln!(w, r#"{{"id":8,"op":"pins"}}"#).unwrap();
        assert!(lines.next().unwrap().unwrap().starts_with(r#"{"id":8,"#));
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_says_how_far_it_is_and_is_given_up() {
    let w = world().await;
    let big = pattern(64 << 20, 7);
    std::fs::write(w.v.disk.path().join("Mixes/long.wav"), &big).unwrap();
    let hash = blake3::hash(&big).to_hex().to_string();
    serve(w.b.apps.clone()).await.unwrap();
    let part = w.b.apps.cache.partial_path(&hash);

    let p = part.clone();
    app(w.b.dir.path(), move |c| {
        let o = c.open_progress("Scratch:Mixes/long.wav").unwrap();
        // Given up once some of it is here (or not, on a machine so fast
        // that it was here before the first step).
        let mut from = None;
        let r = o.wait(|s| match s {
            Step::Fetching { done, from: f, .. } => {
                from.clone_from(f);
                *done == 0
            }
            _ => true,
        });
        assert_eq!(from.as_deref(), Some("Voyager"));
        if let Err(e) = r {
            assert_eq!(e.to_string(), "cancelled");
            let had = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            // Opened again: on from there, to the end.
            let mut first = None;
            let f = c
                .open_progress("Scratch:Mixes/long.wav")
                .unwrap()
                .wait(|s| {
                    if let Step::Fetching { done, size, .. } = s
                        && *done > 0
                    {
                        first.get_or_insert((*done, *size));
                    }
                    true
                })
                .unwrap();
            assert_eq!(f.name, "long.wav");
            if let Some((done, _)) = first {
                assert!(done >= had, "went on from {had}, not from {done}");
            }
        }
        let f = c.open("Scratch:Mixes/long.wav").unwrap();
        assert_eq!(
            blake3::hash(&std::fs::read(&f.path).unwrap())
                .to_hex()
                .to_string(),
            hash
        );
        // A folder is not a file, and what is nowhere says so.
        assert!(c.open_progress("Scratch:Kits").is_err());
        assert!(c.open_progress("nowhere:thing").is_err());
    })
    .await;
    assert!(!part.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_says_once_that_its_computer_is_off() {
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    let v = w.v.a.clone();
    let rt = tokio::runtime::Handle::current();
    app(w.b.dir.path(), move |c| {
        let watch = c.watch("Scratch:notes.txt").unwrap();
        rt.block_on(async { v.provider.get().unwrap().shutdown().await });
        match watch.recv_timeout(Duration::from_secs(60)) {
            Some(Event::Unreachable { device, .. }) => assert_eq!(device, "Voyager"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            watch.recv_timeout(Duration::from_secs(12)),
            None,
            "said once"
        );
    })
    .await;
}
