//! Where a file is saved (drive#272): what an app is told, and when.

use drive_local::{SaveState, StateWatch};

use super::saving::{MIX, adopted_songs, app, save};
use super::*;

fn state(d: &Dev, target: &str) -> (SaveState, Vec<String>) {
    let s = d.apps.save_status(target).unwrap();
    assert_eq!(s.target, target);
    (s.state, s.computers)
}

/// The change that comes next.
fn next(w: &StateWatch) -> SaveState {
    let now = w.next(Duration::from_secs(20)).unwrap();
    now.expect("a change").state
}

fn assert_quiet(w: &StateWatch) {
    assert_eq!(w.next(Duration::from_millis(2500)).unwrap(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_saved_file_is_followed_to_the_drive_each_change_said_once() {
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    // The node takes no blobs for now.
    let down = format!("ws://127.0.0.1:{}/sync", closed_port());
    let node = std::mem::replace(&mut w.b.a.cfg.lock().unwrap().node, down);
    let saved = save(&w.b, "drive:Songs/mix.wav", &pattern(100_000, 9), None)
        .await
        .unwrap();
    assert_eq!(saved.state, SaveState::Sending);
    let a = w.b.a.clone();
    let rt = tokio::runtime::Handle::current();
    app(&w.b, move |c| {
        let watch = c.watch_state("drive:Songs/mix.wav").unwrap();
        assert_eq!(watch.now().state, SaveState::Sending);
        assert_eq!(watch.now().computers, ["Battleship"]);

        rt.block_on(a.drain_pending(true));
        let why = "Drive can't be reached".to_string();
        assert_eq!(next(&watch), SaveState::NotSent { why });
        // Another try that fails the same way is no news.
        rt.block_on(a.drain_pending(true));
        assert_quiet(&watch);

        a.cfg.lock().unwrap().node = node;
        rt.block_on(a.drain_pending(true));
        let there = SaveState::OnDrive { computers: 1 };
        assert_eq!(next(&watch), there);
        assert_quiet(&watch);
        assert_eq!(watch.now().state, there);
        // By any other name.
        let id = format!("file:{}", saved.id.as_ref().unwrap());
        for name in [id, format!("content:{}", saved.hash)] {
            assert_eq!(c.state(&name).unwrap().state, there, "{name}");
        }

        // Into the Trash: said, once.
        let e = tree::resolve(&a.files, "Songs/mix.wav").flatten().unwrap();
        tree::trash(&a.files, e.id).unwrap();
        let gone = watch.next(Duration::from_secs(20)).unwrap_err();
        assert!(gone.to_string().contains("no longer there"), "{gone}");
        assert_quiet(&watch);
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_version_only_another_computer_has_is_waited_for() {
    let w = world().await;
    saved_on_voyager_only(&w, "new take.wav", &pattern(90_000, 6)).await;
    let take = "drive:new take.wav";
    assert_eq!(
        state(&w.v, take),
        (SaveState::Sending, vec!["Voyager".into()])
    );
    let device = "Voyager".to_string();
    assert_eq!(
        state(&w.b, take),
        (SaveState::Waiting { device }, vec!["Voyager".into()])
    );
    w.v.a.drain_pending(true).await;
    let there = (SaveState::OnDrive { computers: 1 }, vec!["Voyager".into()]);
    assert_eq!(state(&w.v, take), there);
    let apps = w.b.apps.clone();
    wait_until("Battleship knows the Drive has it", move || {
        apps.save_status(take).unwrap().state == SaveState::OnDrive { computers: 1 }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_locations_file_is_only_on_its_computer() {
    let w = world().await;
    let kick = "Scratch:Kits/kick.wav";
    let by_disk = w.v.disk.path().join("Kits/kick.wav").display().to_string();
    let here = (SaveState::Here, vec!["Voyager".to_string()]);
    assert_eq!(state(&w.v, kick), here);
    assert_eq!(state(&w.v, &by_disk), here);
    let device = "Voyager".to_string();
    assert_eq!(
        state(&w.b, kick),
        (SaveState::Waiting { device }, vec!["Voyager".into()])
    );
    for nothing in [
        "Scratch:Kits/nope.wav",
        "Scratch:Kits",
        "drive:nope.wav",
        "drive:",
        "file:nonsense",
        "content:12",
        "nope",
    ] {
        assert!(w.v.apps.save_status(nothing).is_err(), "{nothing}");
    }
}

/// A folder synced with the Drive: a change on the disk is on its way from
/// the moment it is there, also before anything has looked at it.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_on_this_disk_is_on_its_way_before_the_next_sync() {
    let w = world().await;
    let folder = adopted_songs(&w).await;
    let here = vec!["Voyager".to_string()];
    assert_eq!(state(&w.v, MIX), (SaveState::Here, here.clone()));
    let (copy, _) = w.v.a.own("Studio/Songs").await.unwrap();
    let there = (SaveState::OnDrive { computers: 1 }, here.clone());
    assert_eq!(state(&w.v, MIX), there);

    std::fs::write(folder.join("mix.wav"), b"a longer second mix").unwrap();
    std::fs::write(folder.join("new.wav"), b"new").unwrap();
    let new = "drive:Studio/Songs/new.wav";
    let on_its_way = (SaveState::Sending, here);
    assert_eq!(state(&w.v, MIX), on_its_way);
    assert_eq!(state(&w.v, new), on_its_way);
    let by_disk = folder.join("mix.wav").display().to_string();
    assert_eq!(state(&w.v, &by_disk), on_its_way);

    w.v.a.reconcile(&copy).await.unwrap();
    assert_eq!(state(&w.v, MIX), there);
    assert_eq!(state(&w.v, new), there);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_watch_of_a_state_ends_with_its_app() {
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    save(&w.b, "drive:Songs/mix.wav", b"mix", None)
        .await
        .unwrap();
    let before = Arc::strong_count(&w.b.apps);
    app(&w.b, |c| {
        let one = c.watch_state("drive:Songs/mix.wav").unwrap();
        let two = c.watch_state("drive:Songs/mix.wav").unwrap();
        drop(one);
        assert_quiet(&two);
        // The app goes with one still open.
        std::mem::forget(two);
    })
    .await;
    let apps = w.b.apps.clone();
    // (This one more.)
    wait_until("nothing is kept for it", move || {
        Arc::strong_count(&apps) == before + 1
    })
    .await;
}
