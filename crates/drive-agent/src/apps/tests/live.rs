//! Files read while they arrive (drive#274): a song on another computer
//! plays before it is here, over a line of a test's own speed.

use std::io::Read;

use drive_local::{CHUNK, Client, How, Part, Stream, StreamProgress, Streaming};

use super::line::Line;
use super::*;

const SEC: Duration = Duration::from_secs(1);
/// Bytes a second of a test's audio: stereo, 24 bit, 48 kHz.
const AUDIO: u64 = 288_000;

async fn app<T: Send + 'static>(dir: &Path, f: impl FnOnce(Client) -> T + Send + 'static) -> T {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || f(Client::connect_in(&dir, "studio").unwrap()))
        .await
        .unwrap()
}

/// Voyager's `Song` folder: `n` tracks of `secs` seconds. Their bytes and
/// their targets.
async fn song(w: &World, n: u8, secs: u64) -> (Vec<Vec<u8>>, Vec<String>) {
    let d = w.v.disk.path().join("Song");
    std::fs::create_dir_all(&d).unwrap();
    let tracks: Vec<Vec<u8>> = (0..n)
        .map(|i| pattern((secs * AUDIO) as usize + 44, 100 + i))
        .collect();
    let mut targets = Vec::new();
    for (i, t) in tracks.iter().enumerate() {
        std::fs::write(d.join(format!("Track {i}.wav")), t).unwrap();
        targets.push(format!("Scratch:Song/Track {i}.wav"));
    }
    serve(w.b.apps.clone()).await.unwrap();
    (tracks, targets)
}

/// Every track whole from the song's start.
fn from_the_start(s: &Stream) -> Vec<Part> {
    (0..s.files().len())
        .map(|i| Part {
            file: i as u32,
            start: 44,
            end: s.file(i).unwrap().len(),
            at_ms: 0,
            len_ms: (s.file(i).unwrap().len() - 44) * 1000 / AUDIO,
        })
        .collect()
}

fn until(s: &Stream, what: &str, f: impl Fn(&StreamProgress) -> bool) -> StreamProgress {
    let end = Instant::now() + 30 * SEC;
    loop {
        assert!(Instant::now() < end, "timed out waiting: {what}");
        if let Some(p) = s.next(SEC).unwrap()
            && f(&p)
        {
            return p;
        }
    }
}

/// In ms.
fn mtime(p: &Path) -> u128 {
    let t = std::fs::metadata(p).unwrap().modified().unwrap();
    t.duration_since(std::time::UNIX_EPOCH).unwrap().as_millis()
}

fn live_files(d: &Dev) -> usize {
    std::fs::read_dir(d.apps.cache.live_dir()).map_or(0, |r| r.count())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_song_plays_from_its_first_seconds() {
    let w = world().await;
    let (tracks, targets) = song(&w, 8, 40).await;
    let all: u64 = tracks.iter().map(|t| t.len() as u64).sum();
    // Their times on their computer, in ms.
    let times: Vec<u128> = (0..8)
        .map(|i| mtime(&w.v.disk.path().join(format!("Song/Track {i}.wav"))))
        .collect();
    // A line five times as quick as the song.
    w.v.apps
        .line_of(Line::new(12_000_000, Duration::from_millis(10)));

    let want = tracks.clone();
    app(w.b.dir.path(), move |c| {
        let s = c
            .stream(Streaming {
                targets: targets.clone(),
                ..Default::default()
            })
            .unwrap();
        // Every file is there at once, of its full size, with its name.
        for (i, t) in want.iter().enumerate() {
            let f = s.file(i).unwrap();
            assert_eq!(f.len(), t.len() as u64);
            assert_eq!(std::fs::metadata(&f.file.path).unwrap().len(), f.len());
            assert_eq!(f.file.name, format!("Track {i}.wav"));
            assert_eq!(f.file.how, How::Arriving);
            assert_eq!(f.from.as_deref(), Some("Voyager"));
            // Its header, by a decoder that reads from the front.
            let mut head = [0; 44];
            f.reader(5 * SEC).read_exact(&mut head).unwrap();
            assert_eq!(head, t[..44]);
        }
        s.plan(from_the_start(&s), Duration::ZERO).unwrap();
        let p = s.until_ready(2 * SEC, 10 * SEC, |_| true).unwrap();
        assert!(p.ready_ms >= 2000 && p.error.is_none());
        assert!(
            p.bytes_done < p.bytes / 2,
            "started with {} of {} bytes here",
            p.bytes_done,
            p.bytes
        );
        assert_eq!(p.bytes, all);
        // What it says can play, can: read as playback does, never waiting.
        for (i, t) in want.iter().enumerate() {
            let n = (2 * AUDIO) as usize;
            let mut two = vec![0; n];
            assert_eq!(s.file(i).unwrap().read_now(&mut two, 44).unwrap(), Some(n));
            assert!(two == t[44..44 + n], "track {i} is not itself");
        }
        // The line is quicker than the song: it says to start at once.
        let p = until(&s, "a rate", |p| p.wait_ms.is_some());
        assert_eq!(p.wait_ms, Some(0), "{p:?}");
        let p = until(&s, "the end", |p| p.done);
        assert_eq!((p.files_done, p.bytes_done, p.ready_ms), (8, all, 40_000));
        for (i, t) in want.iter().enumerate() {
            let here = &s.file(i).unwrap().file.path;
            assert!(std::fs::read(here).unwrap() == *t);
            // (What an app keeps about a file by its time still holds.)
            assert_eq!(mtime(here), times[i], "track {i}");
        }
    })
    .await;

    // Checked and kept like any fetched file, and in no second copy.
    let b = &w.b;
    wait_until("the song is kept", || b.apps.cache.stats() == (8, all)).await;
    wait_until("the live files are gone", || live_files(b) == 0).await;
    let f = b
        .apps
        .open_for(
            1,
            "Scratch:Song/Track 3.wav",
            &OpenOptions::new(),
            "open",
            &nothing,
        )
        .await
        .unwrap();
    assert_eq!(f.how, How::Cached);
    assert_eq!(std::fs::read(&f.path).unwrap(), tracks[3]);
}

#[tokio::test(flavor = "multi_thread")]
async fn located_the_song_comes_from_there() {
    let w = world().await;
    let (tracks, targets) = song(&w, 4, 60).await;
    w.v.apps
        .line_of(Line::new(6_000_000, Duration::from_millis(10)));
    app(w.b.dir.path(), move |c| {
        let s = c
            .stream(Streaming {
                targets,
                ..Default::default()
            })
            .unwrap();
        // All but the last minute's end of track 2.
        let mut parts = from_the_start(&s);
        parts[2].end -= 2_000_000;
        s.plan(parts, Duration::ZERO).unwrap();
        s.until_ready(SEC, 10 * SEC, |_| true).unwrap();
        // To 40 s: what is there comes, not the 30 MB before it. (What was
        // said of the song's start does not count.)
        s.play_from(40 * SEC).unwrap();
        let t = Instant::now();
        let p = s.until_ready(SEC, 10 * SEC, |_| true).unwrap();
        assert_eq!(p.at_ms, 40_000);
        assert!(t.elapsed() < 4 * SEC, "{:?}", t.elapsed());
        assert!(p.bytes_done < p.bytes / 2, "{p:?}");
        let at = 44 + 40 * AUDIO;
        let mut sec = vec![0; AUDIO as usize];
        assert!(s.file(1).unwrap().read_now(&mut sec, at).unwrap().is_some());
        assert!(sec == tracks[1][at as usize..(at + AUDIO) as usize]);
        // Bytes nobody planned: before everything, however far.
        let last = s.file(2).unwrap().len() - 100;
        assert!(!s.file(2).unwrap().is_here(last, last + 100));
        let mut tail = [0; 200];
        let t = Instant::now();
        let n = s
            .file(2)
            .unwrap()
            .read_at(&mut tail, last, 5 * SEC)
            .unwrap();
        assert_eq!((n, &tail[..100]), (100, &tracks[2][last as usize..]));
        assert!(t.elapsed() < 2 * SEC, "{:?}", t.elapsed());
        // A lot in one go is no different.
        let mut much = vec![0; 6_000_000];
        s.file(3).unwrap().read_at(&mut much, 44, 20 * SEC).unwrap();
        assert!(much == tracks[3][44..][..6_000_000]);
    })
    .await;
}

/// The line was slow for a while and the song played on: what it played by
/// in silence is not brought first.
#[tokio::test(flavor = "multi_thread")]
async fn what_has_been_played_by_comes_last() {
    let w = world().await;
    let (_, targets) = song(&w, 4, 60).await;
    let line = Line::new(6_000_000, Duration::from_millis(10));
    w.v.apps.line_of(line.clone());
    app(w.b.dir.path(), move |c| {
        let s = c
            .stream(Streaming {
                targets,
                ..Default::default()
            })
            .unwrap();
        s.plan(from_the_start(&s), Duration::ZERO).unwrap();
        s.until_ready(SEC, 10 * SEC, |_| true).unwrap();
        line.set_rate(200_000);
        for at in 1..=20 {
            s.play_from(at * 3 * SEC / 2).unwrap();
        }
        line.set_rate(6_000_000);
        let t = Instant::now();
        let p = s.until_ready(SEC, 10 * SEC, |_| true).unwrap();
        assert_eq!(p.at_ms, 30_000);
        assert!(t.elapsed() < 4 * SEC, "{:?}", t.elapsed());
        let from = 44 + 20 * AUDIO;
        assert!(!s.file(0).unwrap().is_here(from, from + 5 * AUDIO));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn it_goes_on_after_the_line_drops_and_from_what_came_before() {
    let w = world().await;
    let (tracks, targets) = song(&w, 3, 20).await;
    let line = Line::new(5_000_000, Duration::from_millis(5));
    w.v.apps.line_of(line.clone());
    let all: u64 = tracks.iter().map(|t| t.len() as u64).sum();
    let (apps, dir) = (w.b.apps.clone(), w.b.dir.path().to_path_buf());
    let ts = targets.clone();
    // Closed with some of it here…
    let had = app(&dir, move |c| {
        let s = c
            .stream(Streaming {
                targets: ts,
                ..Default::default()
            })
            .unwrap();
        until(&s, "a quarter", |p| p.bytes_done > p.bytes / 4).bytes_done
    })
    .await;
    // …it goes on from there, also over a line that breaks.
    app(&dir, move |c| {
        let s = c
            .stream(Streaming {
                targets,
                ..Default::default()
            })
            .unwrap();
        let p = s.next(5 * SEC).unwrap().expect("news");
        assert!(p.bytes_done >= had, "{} of {had}", p.bytes_done);
        // Bytes waited for meanwhile come all the same.
        let (f, last) = (s.file(2).unwrap(), tracks[2].len() - 70_000);
        std::thread::scope(|t| {
            let waits = t.spawn(|| {
                let mut b = vec![0; 70_000];
                f.read_at(&mut b, last as u64, 20 * SEC).map(|_| b)
            });
            std::thread::sleep(Duration::from_millis(20));
            for (_, conn) in apps.conns.lock().unwrap().iter() {
                conn.close(0u32.into(), b"the line broke");
            }
            line.set_rate(50_000_000);
            assert!(waits.join().unwrap().unwrap() == tracks[2][last..]);
        });
        let p = until(&s, "the end", |p| p.done);
        assert_eq!((p.bytes_done, p.error), (all, None));
        for (i, t) in tracks.iter().enumerate() {
            assert!(std::fs::read(&s.file(i).unwrap().file.path).unwrap() == *t);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_track_that_changes_meanwhile_fails_alone() {
    let w = world().await;
    let (_, mut targets) = song(&w, 3, 20).await;
    targets.push("Scratch:Song/never there.wav".into());
    w.v.apps
        .line_of(Line::new(8_000_000, Duration::from_millis(5)));
    let other = w.v.disk.path().join("Song/Track 1.wav");
    app(w.b.dir.path(), move |c| {
        let s = c
            .stream(Streaming {
                targets,
                ..Default::default()
            })
            .unwrap();
        assert!(s.files()[3].is_err());
        until(&s, "some of it", |p| p.bytes_done > 1_000_000);
        std::fs::write(&other, pattern(900_000, 9)).unwrap();
        let p = until(&s, "the end", |p| p.done);
        let failed: Vec<u32> = p.failed.iter().map(|f| f.file).collect();
        assert_eq!(failed, [3, 1], "{p:?}");
        assert!(p.failed[1].error.contains("changed"), "{p:?}");
        assert_eq!(p.files_done, 2);
        // Waiting for its bytes says so, instead of waiting for ever.
        let f = s.file(1).unwrap();
        let mut b = [0; 10];
        let at = f.len() - 10;
        assert!(f.read_at(&mut b, at, 10 * SEC).is_err());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_agent_gives_its_files_as_blobs() {
    let w = world().await;
    let (tracks, targets) = song(&w, 3, 5).await;
    w.v.apps
        .old
        .store(true, std::sync::atomic::Ordering::Relaxed);
    app(w.b.dir.path(), move |c| {
        let s = c
            .stream(Streaming {
                targets,
                ..Default::default()
            })
            .unwrap();
        until(&s, "the end", |p| p.done);
        for (i, t) in tracks.iter().enumerate() {
            let f = s.file(i).unwrap();
            assert_eq!(f.from.as_deref(), Some("Voyager"));
            assert!(std::fs::read(&f.file.path).unwrap() == *t);
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_of_the_tree_comes_from_the_node_and_stays() {
    let w = world().await;
    let take = pattern(3_000_000, 21);
    let src = w.v.disk.path().join("take.wav");
    std::fs::write(&src, &take).unwrap();
    let songs = tree::mkdir(&w.v.a.files, None, "Songs").unwrap();
    let id = tree::create_file(&w.v.a.files, Some(songs), "take.wav").unwrap();
    let (hash, size) = w.v.a.write_back(id, &src).await.unwrap();
    tree::set_content(&w.v.a.files, id, size, &hash).unwrap();
    w.v.a.commit_files();
    let (va, h) = (w.v.a.clone(), hash.clone());
    wait_until("the node has it", move || {
        space::holders(&va.space, &h)
            .iter()
            .any(|(w, _)| w == "node")
    })
    .await;
    // Voyager keeps it too, but is off: the node gives it.
    w.v.a.provider.get().unwrap().endpoint().close().await;
    let ba = w.b.a.clone();
    wait_until("it is in the tree", move || {
        tree::resolve(&ba.files, "Songs/take.wav")
            .flatten()
            .is_some_and(|e| !e.hash.is_empty())
    })
    .await;
    serve(w.b.apps.clone()).await.unwrap();
    let want = take.clone();
    app(w.b.dir.path(), move |c| {
        let s = c
            .stream(Streaming {
                targets: vec!["drive:Songs/take.wav".into()],
                ..Default::default()
            })
            .unwrap();
        let f = s.file(0).unwrap();
        assert_eq!(f.file.drive_path.as_deref(), Some("Songs/take.wav"));
        assert!(f.file.path.extension().is_some_and(|e| e == "wav"));
        let mut b = [0; 1000];
        f.read_at(&mut b, 2 * CHUNK - 500, 20 * SEC).unwrap();
        assert!(b[..] == want[2 * CHUNK as usize - 500..][..1000]);
        until(&s, "the end", |p| p.done);
    })
    .await;
    let b = &w.b;
    wait_until("it is in the tree's cache", || b.a.is_cached(&hash)).await;
    assert_eq!(std::fs::read(b.a.cache_path(&hash).unwrap()).unwrap(), take);
}

/// How long until a song of 60 tracks of 100 MB each on another computer
/// plays (docs/app-files.md, "Measured"). By hand, in release; it writes
/// what the line carries in 30 s at most, for each `MBIT`:
/// `cargo test --release -p drive-agent --bin drive -- --ignored --nocapture how_long_until`
#[tokio::test(flavor = "multi_thread")]
#[ignore = "by hand: it moves gigabytes"]
async fn how_long_until_a_song_plays() {
    let env = |k: &str, or: u64| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(or)
    };
    // 100 MB of stereo 24/48 is 5 min 47 s.
    let (tracks, size) = (env("TRACKS", 60), env("SECS", 347) * AUDIO + 44);
    let trip = Duration::from_millis(env("TRIP_MS", 30));
    let w = world().await;
    let d = w.v.disk.path().join("Song");
    std::fs::create_dir_all(&d).unwrap();
    // (Silence, which takes no room on the disk it is read from. Nothing on
    // the way makes it smaller.)
    let targets: Vec<String> = (0..tracks)
        .map(|i| {
            let f = std::fs::File::create(d.join(format!("Track {i}.wav"))).unwrap();
            f.set_len(size).unwrap();
            format!("Scratch:Song/Track {i}.wav")
        })
        .collect();
    serve(w.b.apps.clone()).await.unwrap();
    for mbit in std::env::var("MBIT")
        .unwrap_or_else(|_| "200,100,50".into())
        .split(',')
        .map(|m| m.trim().parse::<u64>().unwrap())
    {
        w.v.apps.line_of(Line::new(mbit * 1_000_000 / 8, trip));
        let targets = targets.clone();
        app(w.b.dir.path(), move |c| {
            let t = Instant::now();
            let s = c
                .stream(Streaming {
                    targets,
                    ..Default::default()
                })
                .unwrap();
            let there = t.elapsed();
            for i in 0..s.files().len() {
                let mut head = [0; 44];
                s.file(i)
                    .unwrap()
                    .reader(60 * SEC)
                    .read_exact(&mut head)
                    .unwrap();
            }
            let heads = t.elapsed();
            s.plan(from_the_start(&s), Duration::ZERO).unwrap();
            // A bar of 4/4 at 120 bpm.
            let mut bar = None;
            let p = loop {
                let p = s.next(SEC).unwrap();
                let Some(p) = p else { continue };
                if p.ready_ms >= 2000 {
                    bar.get_or_insert_with(|| t.elapsed());
                }
                // Safe to start: it will not run dry.
                if (bar.is_some() && p.wait_ms == Some(0)) || t.elapsed() > 30 * SEC {
                    break p;
                }
            };
            println!(
                "{mbit} Mbit/s: files {there:?}, headers {heads:?}, first bar {bar:?}, \
                 safe to start {:?} (wait {:?}), {} MB of {} MB, {} MB/s",
                t.elapsed(),
                p.wait_ms,
                p.bytes_done / 1_000_000,
                p.bytes / 1_000_000,
                p.rate / 1_000_000
            );
        })
        .await;
        // Cold again.
        wait_until("it is let go", || {
            w.b.apps
                .live
                .lock()
                .unwrap()
                .values()
                .all(|f| f.strong_count() == 0)
        })
        .await;
        let _ = std::fs::remove_dir_all(w.b.apps.cache.live_dir());
    }
}
