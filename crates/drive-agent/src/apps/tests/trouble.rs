//! What goes wrong while a file is open or saved is said soon and in words,
//! and nothing stands still: a full disk, a computer that goes away.

use drive_local::{Client, How, SaveAs, Step, Streaming};

use super::*;

const MB: u64 = 1_000_000;

async fn app<T: Send + 'static>(dir: &Path, f: impl FnOnce(Client) -> T + Send + 'static) -> T {
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || f(Client::connect_in(&dir, "studio").unwrap()))
        .await
        .unwrap()
}

/// This computer's disk is one of 20 MB (1 MB of which stays free) with
/// `free` bytes left.
fn disk(d: &Dev, free: u64) {
    *d.apps.disk.lock().unwrap() = Some((20 * MB, free));
}

fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_does_not_fit_is_refused_before_it_is_fetched() {
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    let (kick, snare) = (pattern(40_000, 2), pattern(50_000, 3));
    let dir = w.b.dir.path();
    app(dir, |c| c.open("Scratch:Kits/snare.wav").unwrap()).await;
    let (leases, old) = (w.b.a.leases.clone(), hash(&snare));
    wait_until("the app's files are let go", || !leases.holds_hash(&old)).await;
    assert!(w.b.apps.cache.has(&old));

    // An old copy nobody has open makes room for the next file…
    disk(&w.b, MB + 10_000);
    let apps = w.b.apps.clone();
    app(dir, move |c| {
        let f = c.open("Scratch:Kits/kick.wav").unwrap();
        assert_eq!(std::fs::read(f.path).unwrap(), kick);
        assert!(!apps.cache.has(&old));
        // …the one an app has open does not, not even when that would do…
        *apps.disk.lock().unwrap() = Some((20 * MB, MB + 30_000));
        let started = Instant::now();
        let e = c.open("Scratch:Kits/snare.wav").unwrap_err().to_string();
        assert!(e.contains("no room on this computer's disk"), "{e}");
        assert!(apps.cache.has(&hash(&kick)));
        // …and a song that does not fit is not begun.
        let song = Streaming {
            targets: vec!["Scratch:Mixes/take.wav".into()],
            ..Default::default()
        };
        let e = c.stream(song).map(|_| ()).unwrap_err().to_string();
        assert!(e.contains("3 MB needed, 2 MB free"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(apps.cache.partial_stats().1, 0, "not a byte came");
        // With room again, all is well.
        *apps.disk.lock().unwrap() = None;
        c.open("Scratch:Mixes/take.wav").unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_save_takes_the_last_of_the_disk() {
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    disk(&w.b, 1000);
    let mix = pattern(200_000, 9);
    let own = tempfile::tempdir().unwrap();
    let from = own.path().join("mix.wav");
    std::fs::write(&from, &mix).unwrap();
    let saved = app(w.b.dir.path(), move |c| {
        c.save(SaveAs {
            target: "drive:Songs/mix.wav".into(),
            from,
            ..Default::default()
        })
    })
    .await
    .unwrap();
    assert_eq!(saved.hash, hash(&mix));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_computer_that_goes_away_while_its_file_comes_is_said_soon() {
    let w = world().await;
    let big = std::fs::File::create(w.v.disk.path().join("Mixes/long.wav")).unwrap();
    big.set_len(512 << 20).unwrap();
    drop(big);
    serve(w.b.apps.clone()).await.unwrap();
    let own = w.b.disk.path().join("own.wav");
    std::fs::write(&own, b"own").unwrap();
    let v = w.v.a.clone();
    let rt = tokio::runtime::Handle::current();
    app(w.b.dir.path(), move |c| {
        let mut gone = None;
        let got = c
            .open_progress("Scratch:Mixes/long.wav")
            .unwrap()
            .wait(|s| {
                if let Step::Fetching { done, .. } = s
                    && *done > 0
                    && gone.is_none()
                {
                    gone = Some(Instant::now());
                    let v = v.clone();
                    rt.block_on(async move { v.provider.get().unwrap().shutdown().await });
                }
                true
            });
        // (Or it was here first, on a machine so fast.)
        let Err(e) = got else { return };
        let since = gone.expect("it had begun").elapsed();
        assert!(since < Duration::from_secs(40), "{since:?}");
        assert!(e.to_string().contains("Voyager"), "{e}");
        // The next try says so too, and quickly.
        let started = Instant::now();
        let e = c.open("Scratch:Mixes/long.wav").unwrap_err().to_string();
        assert!(e.contains("can") && e.contains("reached"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(15));
        // What is on this computer is not held up by it.
        let f = c.open(&own.display().to_string()).unwrap();
        assert_eq!(f.how, How::Local);
    })
    .await;
}
