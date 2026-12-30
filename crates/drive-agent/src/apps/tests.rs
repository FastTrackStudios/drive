//! Files for apps, end to end in one process: a node, two agents (Voyager
//! has the files, Battleship's apps want them) talking over iroh (direct
//! addresses only), and apps on the socket through `drive-local`.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use drive_files::{projects, space, tree};
use drive_local::{Event, How, OpenOptions};

use super::resolve::Source;
use super::*;
use crate::agent::{Agent, Config};

pub(super) mod line;
mod live;
mod opening;
mod saving;
mod state;
mod trouble;

#[cfg(unix)]
fn mode_of(p: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

#[test]
fn port_tokens_are_full_length_and_unpredictable() {
    // Same process, same thread, same millisecond: still different tokens.
    let (a, b) = (new_token().unwrap(), new_token().unwrap());
    assert_ne!(a, b);
    for t in [&a, &b] {
        assert_eq!(t.len(), 64);
        assert!(t.bytes().all(|c| c.is_ascii_hexdigit()));
    }
}

#[test]
fn large_app_cache_budgets_do_not_wrap() {
    let budget = Settings {
        budget_gib: Some(1 << 34),
        ..Default::default()
    };
    assert_eq!(budget.budget(), u64::MAX);
}

async fn node() -> (String, tempfile::TempDir) {
    let data = tempfile::tempdir().unwrap();
    let opts = drive_node::Options {
        no_backfill: true,
        no_iroh: true,
        ..Default::default()
    };
    let app = drive_node::router(data.path(), Vec::new(), opts).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    (format!("http://{addr}"), data)
}

struct Dev {
    a: Arc<Agent>,
    apps: Arc<Apps>,
    dir: tempfile::TempDir,
    disk: tempfile::TempDir,
}

async fn device(url: &str, id: &str, name: &str) -> Dev {
    let dir = tempfile::tempdir().unwrap();
    let disk = tempfile::tempdir().unwrap();
    let cfg = Config {
        node: format!("{}/sync", url.replace("http", "ws")),
        space: "home".into(),
        device_id: id.into(),
        device_name: name.into(),
        storages: Vec::new(),
        pins: Vec::new(),
        token: None,
        token_expires: None,
        token_since: None,
        signed_in_as: None,
        allow_evict: false,
        relay: None,
        allow_rule_moves: false,
        issuer: None,
        peers: Vec::new(),
        kache: Default::default(),
        apps: Default::default(),
        server: Default::default(),
        search: Default::default(),
        stay_home: None,
    };
    cfg.save(dir.path()).unwrap();
    #[cfg(unix)]
    assert_eq!(mode_of(&dir.path().join("config.json")), 0o600);
    let a = Agent::start_with(dir.path(), cfg, name, dir.path().join("state")).await;
    a.drive.online().await;
    space::add_device(&a.space, &crate::agent::this_device(id, name)).unwrap();
    a.commit_space();
    let a = Arc::new(a);
    let apps = Apps::open(&a).unwrap();
    a.start_transfer_with(
        drive_transfer::Settings {
            relay: None,
            local_only: true,
        },
        vec![peer::protocol(&a, &apps)],
    )
    .await
    .unwrap();
    Dev { a, apps, dir, disk }
}

async fn wait_until(what: &str, f: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(20);
    while !f() {
        assert!(Instant::now() < until, "timed out waiting: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn pattern(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| ((i as u64).wrapping_mul(2654435761) >> 7) as u8 ^ seed)
        .collect()
}

struct World {
    _node: tempfile::TempDir,
    url: String,
    v: Dev,
    b: Dev,
    loc: drive_files::space::Location,
}

/// Voyager has `Scratch` (a take, two drum samples, a note); Battleship
/// has nothing. Both see each other's endpoint and Voyager's location.
async fn world() -> World {
    let (url, node_dir) = node().await;
    let v = device(&url, "voyager", "Voyager").await;
    let b = device(&url, "battleship", "Battleship").await;
    let d = v.disk.path();
    std::fs::create_dir_all(d.join("Mixes")).unwrap();
    std::fs::create_dir_all(d.join("Kits")).unwrap();
    std::fs::write(d.join("Mixes/take.wav"), pattern(3_000_000, 1)).unwrap();
    std::fs::write(d.join("Kits/kick.wav"), pattern(40_000, 2)).unwrap();
    std::fs::write(d.join("Kits/snare.wav"), pattern(50_000, 3)).unwrap();
    std::fs::write(d.join("notes.txt"), b"bridge twice").unwrap();
    let loc = v.a.add_location("Scratch", d).unwrap();
    v.a.index_location(&loc).await.unwrap();
    let (va, ba) = (v.a.clone(), b.a.clone());
    wait_until(
        "each sees the other's endpoint and the location",
        move || {
            let eb = space::endpoints(&ba.space);
            let ev = space::endpoints(&va.space);
            eb.contains_key("voyager")
                && ev.contains_key("battleship")
                && space::locations(&ba.space)
                    .iter()
                    .any(|l| l.name == "Scratch")
        },
    )
    .await;
    World {
        _node: node_dir,
        url,
        v,
        b,
        loc,
    }
}

fn nothing(_: u64) {}

/// Every file under a folder: path → (bytes' BLAKE3, mtime, mode).
fn snapshot(root: &Path) -> BTreeMap<String, (String, std::time::SystemTime, u32)> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            let m = std::fs::metadata(&p).unwrap();
            #[cfg(unix)]
            let mode = std::os::unix::fs::PermissionsExt::mode(&m.permissions());
            #[cfg(not(unix))]
            let mode = 0;
            let rel = p.strip_prefix(root).unwrap().display().to_string();
            if m.is_dir() {
                out.insert(rel, (String::new(), m.modified().unwrap(), mode));
                stack.push(p);
            } else {
                let b = std::fs::read(&p).unwrap();
                out.insert(
                    rel,
                    (
                        blake3::hash(&b).to_hex().to_string(),
                        m.modified().unwrap(),
                        mode,
                    ),
                );
            }
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn open_resolves_each_kind_of_source() {
    let w = world().await;
    let opts = OpenOptions::new();

    // This device's own location: the file itself, never copied.
    let f =
        w.v.apps
            .open_for(1, "Scratch:Kits/kick.wav", &opts, "open", &nothing)
            .await
            .unwrap();
    assert_eq!(f.how, How::Local);
    assert_eq!(
        f.path,
        std::fs::canonicalize(w.v.disk.path().join("Kits/kick.wav")).unwrap()
    );
    assert_eq!(f.hash, None);
    assert_eq!(w.v.apps.cache.stats().0, 0, "nothing copied");
    // Asked for its hash: one read, the full BLAKE3.
    let mut with_hash = OpenOptions::new();
    with_hash.hash = true;
    let f =
        w.v.apps
            .open_for(1, "Scratch:Kits/kick.wav", &with_hash, "open", &nothing)
            .await
            .unwrap();
    assert_eq!(
        f.hash.unwrap(),
        blake3::hash(&pattern(40_000, 2)).to_hex().to_string()
    );
    // An absolute path here, and this device by name with its path.
    let abs = w.v.disk.path().join("notes.txt").display().to_string();
    assert_eq!(
        w.v.apps
            .open_for(1, &abs, &opts, "open", &nothing)
            .await
            .unwrap()
            .how,
        How::Local
    );
    assert_eq!(
        w.v.apps
            .open_for(1, &format!("Voyager:{abs}"), &opts, "open", &nothing)
            .await
            .unwrap()
            .how,
        How::Local
    );

    // Another computer's location: fetched over iroh into the app cache.
    let take = pattern(3_000_000, 1);
    let take_hash = blake3::hash(&take).to_hex().to_string();
    let f =
        w.b.apps
            .open_for(1, "Scratch:Mixes/take.wav", &opts, "open", &nothing)
            .await
            .unwrap();
    assert_eq!(f.how, How::Fetched);
    assert_eq!(f.hash.as_deref(), Some(take_hash.as_str()));
    assert!(f.path.starts_with(w.b.dir.path().join("app-cache/objects")));
    assert_eq!(std::fs::read(&f.path).unwrap(), take);
    let again =
        w.b.apps
            .open_for(1, "Scratch:Mixes/take.wav", &opts, "open", &nothing)
            .await
            .unwrap();
    assert_eq!(
        (again.how, again.path.clone()),
        (How::Cached, f.path.clone())
    );
    // By content: its full hash, and its sampled hash (an index's).
    let c =
        w.b.apps
            .open_for(1, &format!("content:{take_hash}"), &opts, "open", &nothing)
            .await
            .unwrap();
    assert_eq!((c.how, c.path), (How::Cached, f.path.clone()));
    let sampled = drive_files::hash::sampled(&w.v.disk.path().join("Kits/snare.wav")).unwrap();
    let s =
        w.b.apps
            .open_for(1, &format!("content:{sampled}"), &opts, "open", &nothing)
            .await
            .unwrap();
    assert_eq!(s.how, How::Fetched);
    assert_eq!(std::fs::read(&s.path).unwrap(), pattern(50_000, 3));
    // A browsed file of another computer, by its device and path.
    let browsed = format!("Voyager:{}", w.v.disk.path().join("notes.txt").display());
    let n =
        w.b.apps
            .open_for(1, &browsed, &opts, "open", &nothing)
            .await;
    // Only under the device's roots (its disks and home): a scratch folder
    // elsewhere is refused, which is the confinement working.
    let under_a_root = w.v.a.browse_roots().iter().any(|r| {
        std::fs::canonicalize(w.v.disk.path())
            .unwrap()
            .starts_with(&r.mount)
    });
    match n {
        Ok(n) => {
            assert!(under_a_root);
            assert_eq!(n.how, How::Fetched);
            assert_eq!(std::fs::read(&n.path).unwrap(), b"bridge twice");
        }
        Err(e) => assert!(!under_a_root, "{e}"),
    }

    // A Drive tree file whose blob is on the node: into the tree's cache.
    let lyrics = b"amazing grace, verse 2".to_vec();
    let lh = blake3::hash(&lyrics).to_hex().to_string();
    let put = reqwest::Client::new()
        .put(format!("{}/blobs/{lh}", w.url))
        .body(lyrics.clone())
        .send()
        .await
        .unwrap();
    assert!(put.status().is_success());
    let songs = tree::mkdir(&w.v.a.files, None, "Songs").unwrap();
    let fid = tree::create_file(&w.v.a.files, Some(songs), "lyrics.txt").unwrap();
    tree::set_content(&w.v.a.files, fid, lyrics.len() as u64, &lh).unwrap();
    w.v.a.commit_files();
    let bf = w.b.a.clone();
    wait_until("the tree reaches Battleship", move || {
        tree::resolve(&bf.files, "Songs/lyrics.txt")
            .flatten()
            .is_some()
    })
    .await;
    let t =
        w.b.apps
            .open_for(1, "drive:Songs/lyrics.txt", &opts, "open", &nothing)
            .await
            .unwrap();
    assert_eq!(t.how, How::Fetched);
    assert_eq!(t.path, w.b.a.cache_path(&lh).unwrap());
    assert_eq!(std::fs::read(&t.path).unwrap(), lyrics);
    assert_eq!(
        w.b.apps
            .open_for(1, "drive:Songs/lyrics.txt", &opts, "open", &nothing)
            .await
            .unwrap()
            .how,
        How::Cached
    );

    // A tree file only another device keeps (not on the node): from it.
    let only = pattern(700_000, 9);
    let oh = blake3::hash(&only).to_hex().to_string();
    std::fs::write(w.v.a.cache_path(&oh).unwrap(), &only).unwrap();
    space::set_held(&w.v.a.space, "voyager", &oh, Some("local")).unwrap();
    w.v.a.commit_space();
    let bs = w.b.a.clone();
    let oh2 = oh.clone();
    wait_until("the holding reaches Battleship", move || {
        !space::holders(&bs.space, &oh2).is_empty()
    })
    .await;
    let o =
        w.b.apps
            .open_for(1, &format!("content:{oh}"), &opts, "open", &nothing)
            .await
            .unwrap();
    assert_eq!(o.how, How::Fetched);
    assert_eq!(std::fs::read(&o.path).unwrap(), only);

    // Voyager goes away: what Battleship fetched still opens, from its cache.
    w.v.a.provider.get().unwrap().shutdown().await;
    let off =
        w.b.apps
            .open_for(1, "Scratch:Mixes/take.wav", &opts, "open", &nothing)
            .await
            .unwrap();
    assert_eq!((off.how, off.path), (How::Cached, f.path));
    let e =
        w.b.apps
            .open_for(1, "Scratch:notes.txt", &opts, "open", &nothing)
            .await
            .unwrap_err();
    assert!(e.contains("cannot be reached"), "{e}");
    // Nonsense is refused with a reason.
    assert!(w.b.apps.resolve("nowhere:thing").await.is_err());
    assert!(
        w.b.apps
            .resolve("drive:Songs")
            .await
            .unwrap_err()
            .contains("folder")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_complete_partial_ignores_the_range_error_body() {
    let (url, _node) = node().await;
    let device = device(&url, "range-test", "Range test").await;
    let bytes = b"already downloaded";
    let hash = blake3::hash(bytes).to_hex().to_string();
    let path = device.a.cache_path(&hash).unwrap();
    let partial = path.with_extension("part");
    std::fs::write(&partial, bytes).unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = axum::Router::new().route(
        "/blobs/{hash}",
        axum::routing::get(move |headers: axum::http::HeaderMap| async move {
            assert_eq!(headers["range"], format!("bytes={}-", bytes.len()));
            (
                axum::http::StatusCode::RANGE_NOT_SATISFIABLE,
                "range outside the file",
            )
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    device.a.cfg.lock().unwrap().node = format!("ws://{address}/sync");

    let result = device
        .apps
        .materialize(
            &Source::Tree {
                hash,
                size: bytes.len() as u64,
            },
            &OpenOptions::new(),
            &nothing,
        )
        .await;
    server.abort();

    let file = result.unwrap();
    assert_eq!(file.path, path);
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    assert!(!partial.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_fetch_resumes_and_partials_are_never_handed_out() {
    let w = world().await;
    let big = pattern(48 << 20, 7);
    std::fs::write(w.v.disk.path().join("Mixes/long.wav"), &big).unwrap();
    let h = blake3::hash(&big).to_hex().to_string();
    let src = w.b.apps.resolve("Scratch:Mixes/long.wav").await.unwrap();
    assert!(matches!(src, Source::Remote { .. }));

    // A fetch stopped part way (the app went, the agent stopped).
    let seen = Arc::new(AtomicU64::new(0));
    let (apps, s2, src2) = (w.b.apps.clone(), seen.clone(), src.clone());
    let task = tokio::spawn(async move {
        let on = move |n: u64| s2.store(n, Ordering::SeqCst);
        apps.materialize(&src2, &OpenOptions::new(), &on).await
    });
    let until = Instant::now() + Duration::from_secs(60);
    while seen.load(Ordering::SeqCst) < (4 << 20) && !task.is_finished() {
        assert!(Instant::now() < until);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    task.abort();
    let _ = task.await;
    let part = w.b.apps.cache.partial_path(&h);
    let had = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if had > 0 {
        assert!(
            !w.b.apps.cache.has(&h),
            "a partial file is never a cache entry"
        );
        assert!(had < big.len() as u64);
    }

    // A partial whose bytes are right resumes from where it stopped.
    std::fs::write(&part, &big[..(5 << 20) + 123]).unwrap();
    let first = Arc::new(AtomicU64::new(u64::MAX));
    let f2 = first.clone();
    let on = move |n: u64| {
        let _ = f2.compare_exchange(u64::MAX, n, Ordering::SeqCst, Ordering::SeqCst);
    };
    let f =
        w.b.apps
            .materialize(&src, &OpenOptions::new(), &on)
            .await
            .unwrap();
    assert_eq!(
        first.load(Ordering::SeqCst),
        (5 << 20) + 123,
        "resumed, not restarted"
    );
    assert_eq!(f.how, How::Fetched);
    assert_eq!(std::fs::read(&f.path).unwrap(), big);
    assert!(!part.exists());

    // A partial whose bytes are wrong is caught by the hash and let go;
    // the next ask fetches it whole.
    std::fs::write(w.v.disk.path().join("Mixes/other.wav"), pattern(2 << 20, 8)).unwrap();
    let oh = blake3::hash(&pattern(2 << 20, 8)).to_hex().to_string();
    let other = w.b.apps.resolve("Scratch:Mixes/other.wav").await.unwrap();
    let opart = w.b.apps.cache.partial_path(&oh);
    std::fs::write(&opart, vec![0u8; 1 << 20]).unwrap();
    let e =
        w.b.apps
            .materialize(&other, &OpenOptions::new(), &nothing)
            .await
            .unwrap_err();
    assert!(e.contains("do not match"), "{e}");
    assert!(!w.b.apps.cache.has(&oh) && !opart.exists());
    let f =
        w.b.apps
            .materialize(&other, &OpenOptions::new(), &nothing)
            .await
            .unwrap();
    assert_eq!(std::fs::read(&f.path).unwrap(), pattern(2 << 20, 8));
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_an_evicted_cache_entry_does_not_return_a_missing_path() {
    let (url, _node) = node().await;
    let device = device(&url, "lease-test", "Lease test").await;
    let bytes = b"cached bytes";
    let hash = blake3::hash(bytes).to_hex().to_string();
    let cache = &device.apps.cache;
    std::fs::write(cache.partial_path(&hash), bytes).unwrap();
    let path = cache.commit(&hash, bytes.len() as u64, &|_| false).unwrap();
    let conn = 1;
    device.a.leases.open(conn, "test app");

    let on_bytes = |_| cache.set_budget(0, &|h| device.a.leases.holds_hash(h));
    let result = device
        .apps
        .open_for(
            conn,
            &format!("content:{hash}"),
            &OpenOptions::new(),
            "open",
            &on_bytes,
        )
        .await;

    assert!(!path.exists(), "the callback must evict the selected file");
    assert!(result.is_err(), "the app must not receive a missing path");
    assert!(!device.a.leases.holds_hash(&hash));
}

#[tokio::test(flavor = "multi_thread")]
async fn pinned_files_are_not_evicted_and_leases_end_with_the_app() {
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    let dir = w.b.dir.path().to_path_buf();
    let take_hash = blake3::hash(&pattern(3_000_000, 1)).to_hex().to_string();
    let snare_hash = blake3::hash(&pattern(50_000, 3)).to_hex().to_string();

    // An app opens the take through the socket and holds it.
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let d2 = dir.clone();
    let app = std::thread::spawn(move || {
        let c = drive_local::Client::connect_in(&d2, "studio").unwrap();
        let f = c.open("Scratch:Mixes/take.wav").unwrap();
        assert_eq!(f.how, How::Fetched);
        let pins = c.pins().unwrap();
        assert!(pins.iter().any(|p| p.path == f.path
            && p.holders[0].app == "studio"
            && p.holders[0].why == "open"));
        let st = c.status().unwrap();
        assert!(st.apps.contains(&"studio".to_string()) && st.cache_files >= 1);
        // Hold it until told to go.
        rx.recv().unwrap();
        drop(c);
    });
    let leases = w.b.a.leases.clone();
    let th = take_hash.clone();
    wait_until("the app holds the take", move || leases.holds_hash(&th)).await;
    // Another file comes into the cache, held by no one.
    let s =
        w.b.apps
            .open_for(
                99,
                "Scratch:Kits/snare.wav",
                &OpenOptions::new(),
                "open",
                &nothing,
            )
            .await
            .unwrap();
    assert!(w.b.apps.cache.has(&snare_hash) && s.how == How::Fetched);
    // The budget shrinks to nothing: only what no app holds goes.
    let l = w.b.a.leases.clone();
    w.b.apps.cache.set_budget(1, &move |h| l.holds_hash(h));
    assert!(w.b.apps.cache.has(&take_hash), "held by an app: kept");
    assert!(!w.b.apps.cache.has(&snare_hash), "held by no one: let go");
    // The placement pass skips what apps hold, too.
    assert!(w.b.a.leases.holds_hash(&take_hash));

    // The app goes: its lease ends, and the take can go.
    tx.send(()).unwrap();
    app.join().unwrap();
    let leases = w.b.a.leases.clone();
    let th = take_hash.clone();
    wait_until("the lease ended with the connection", move || {
        !leases.holds_hash(&th)
    })
    .await;
    assert!(w.b.a.leases.pins().is_empty());
    let l = w.b.a.leases.clone();
    w.b.apps.cache.set_budget(1, &move |h| l.holds_hash(h));
    assert!(!w.b.apps.cache.has(&take_hash));

    // Release by hand, without disconnecting.
    let d3 = dir.clone();
    tokio::task::spawn_blocking(move || {
        let c = drive_local::Client::connect_in(&d3, "player").unwrap();
        c.open("Scratch:Kits/kick.wav").unwrap();
        assert_eq!(c.pins().unwrap().len(), 1);
        c.release("Scratch:Kits/kick.wav").unwrap();
        assert!(c.pins().unwrap().is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn only_this_user_on_loopback_gets_in() {
    // Never a non-loopback address.
    assert!(bind_loopback("0.0.0.0:0".parse().unwrap()).await.is_err());
    assert!(
        bind_loopback("192.168.1.20:0".parse().unwrap())
            .await
            .is_err()
    );
    // Another user on the socket is refused.
    assert!(uid_allowed(1000, 1000) && !uid_allowed(1001, 1000) && !uid_allowed(0, 1000));

    let (url, _node) = node().await;
    let d = device(&url, "battleship", "Battleship").await;
    std::fs::write(d.disk.path().join("a.wav"), b"RIFF").unwrap();
    let abs = d.disk.path().join("a.wav").display().to_string();
    // The socket is this user's only.
    serve(d.apps.clone()).await.unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(d.dir.path().join(drive_local::SOCKET)).unwrap();
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        // A second agent in the same folder does not take the socket over.
        assert!(bind_socket(d.dir.path()).unwrap_err().contains("already"));
    }
    // The loopback port: the token in `app.port` lets an app in…
    let port_dir = tempfile::tempdir().unwrap();
    let (l, token) = bind_port(port_dir.path(), 0).await.unwrap();
    #[cfg(unix)]
    assert_eq!(
        mode_of(&port_dir.path().join(drive_local::PORT_FILE)),
        0o600
    );
    tokio::spawn(accept_tcp(d.apps.clone(), l, token));
    let (pd, a2) = (port_dir.path().to_path_buf(), abs.clone());
    tokio::task::spawn_blocking(move || {
        let c = drive_local::Client::connect_in(&pd, "tcp-app").unwrap();
        assert_eq!(c.open(&a2).unwrap().how, How::Local);
    })
    .await
    .unwrap();
    // …and a wrong one does not.
    let text = std::fs::read_to_string(port_dir.path().join(drive_local::PORT_FILE)).unwrap();
    let mut pf: drive_local::proto::PortFile = serde_json::from_str(&text).unwrap();
    pf.token = "guess".into();
    let bad = tempfile::tempdir().unwrap();
    std::fs::write(
        bad.path().join(drive_local::PORT_FILE),
        serde_json::to_string(&pf).unwrap(),
    )
    .unwrap();
    let bd = bad.path().to_path_buf();
    let r = tokio::task::spawn_blocking(move || {
        drive_local::Client::connect_in(&bd, "intruder").map(|_| ())
    })
    .await
    .unwrap();
    assert!(matches!(r, Err(drive_local::Error::Refused(_))), "{r:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn location_files_are_never_written() {
    let w = world().await;
    serve(w.v.apps.clone()).await.unwrap();
    let root = w.v.disk.path().to_path_buf();
    // Read-only files in read-only folders: anything that tried to write
    // would fail, and nothing may change either way.
    #[cfg(unix)]
    fn lock(root: &Path, on: bool) {
        use std::os::unix::fs::PermissionsExt;
        let mut stack = vec![root.to_path_buf()];
        let mut dirs = Vec::new();
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p.clone());
                    dirs.push(p);
                } else {
                    std::fs::set_permissions(
                        &p,
                        std::fs::Permissions::from_mode(if on { 0o444 } else { 0o644 }),
                    )
                    .unwrap();
                }
            }
        }
        dirs.push(root.to_path_buf());
        for d in dirs {
            std::fs::set_permissions(
                &d,
                std::fs::Permissions::from_mode(if on { 0o555 } else { 0o755 }),
            )
            .unwrap();
        }
    }
    #[cfg(unix)]
    lock(&root, true);
    let before = snapshot(&root);

    // This device's apps: open (with the hash), resolve a list, warm the
    // folder, watch a file.
    let vd = w.v.dir.path().to_path_buf();
    tokio::task::spawn_blocking(move || {
        let c = drive_local::Client::connect_in(&vd, "studio").unwrap();
        let mut o = OpenOptions::new();
        o.hash = true;
        let f = c.open_with("Scratch:Mixes/take.wav", o).unwrap();
        assert_eq!(f.how, How::Local);
        let all = c
            .resolve_many(&[
                "Scratch:Kits/kick.wav",
                "Scratch:Kits/snare.wav",
                "Scratch:notes.txt",
                "Scratch:nope.wav",
            ])
            .unwrap();
        assert_eq!(
            all.iter()
                .filter(|r| r.file.as_ref().is_some_and(|f| f.how == How::Local))
                .count(),
            3
        );
        assert!(all[3].error.is_some());
        let job = c
            .warm(drive_local::Warm {
                targets: vec!["Scratch:Kits".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!((job.started.files, job.started.here), (2, 2));
        let done = job.wait().unwrap();
        assert_eq!(done.files_done, 2);
        let _w = c.watch("Scratch:notes.txt").unwrap();
        std::thread::sleep(Duration::from_millis(1500));
    })
    .await
    .unwrap();
    // Another computer fetches them all.
    for f in [
        "Scratch:Mixes/take.wav",
        "Scratch:Kits/kick.wav",
        "Scratch:notes.txt",
    ] {
        w.b.apps
            .open_for(1, f, &OpenOptions::new(), "open", &nothing)
            .await
            .unwrap();
    }
    assert_eq!(
        snapshot(&root),
        before,
        "names, bytes, times and modes unchanged"
    );
    assert_eq!(
        w.v.apps.cache.stats().0,
        0,
        "nothing of its own copied into its cache"
    );
    #[cfg(unix)]
    lock(&root, false);
}

#[tokio::test(flavor = "multi_thread")]
async fn warming_a_project_streams_progress_and_watches_see_new_versions() {
    let w = world().await;
    serve(w.b.apps.clone()).await.unwrap();
    serve(w.v.apps.clone()).await.unwrap();
    // A song whose audio is Voyager's Scratch.
    let id = projects::add_project(&w.v.a.space, "Amazing Grace", "MusicRecording").unwrap();
    projects::add_part(&w.v.a.space, &id, "Audio", &w.loc.id, "").unwrap();
    w.v.a.commit_space();
    let bs = w.b.a.clone();
    wait_until("the project reaches Battleship", move || {
        projects::projects(&bs.space)
            .iter()
            .any(|p| p.name == "Amazing Grace")
    })
    .await;

    let bd = w.b.dir.path().to_path_buf();
    let events = tokio::task::spawn_blocking(move || {
        let c = drive_local::Client::connect_in(&bd, "studio").unwrap();
        let job = c
            .warm(drive_local::Warm {
                project: Some("Amazing Grace".into()),
                kinds: vec!["audio".into()],
                priority: drive_local::Priority::High,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(job.started.files, 3, "the three .wav files, not the note");
        assert_eq!(job.started.here, 0);
        let mut events = Vec::new();
        while let Some(e) = job.recv() {
            let done = matches!(e, Event::Done(_));
            events.push(e);
            if done {
                break;
            }
        }
        // Warmed again: all here.
        let again = c
            .warm(drive_local::Warm {
                project: Some("Amazing Grace".into()),
                kinds: vec!["audio".into()],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(again.started.here, 3);
        // The warmed files are held by this app.
        assert_eq!(c.pins().unwrap().len(), 3);
        events
    })
    .await
    .unwrap();
    let Some(Event::Done(last)) = events.last() else {
        panic!("no done event: {events:?}")
    };
    assert_eq!((last.files, last.files_done, last.files_failed), (3, 3, 0));
    assert_eq!(last.bytes_done, 3_000_000 + 40_000 + 50_000);
    let ready: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Progress(p) => p
                .file
                .as_ref()
                .filter(|f| f.state == drive_local::FileState::Ready),
            _ => None,
        })
        .collect();
    assert_eq!(ready.len(), 3);
    assert!(
        ready
            .iter()
            .all(|f| f.file.as_ref().is_some_and(|x| x.how == How::Fetched))
    );
    assert!(events.iter().any(|e| matches!(e, Event::Progress(p) if p.file.as_ref().is_some_and(|f| f.state == drive_local::FileState::Fetching))));

    // Watches: Voyager's own file changes; Battleship hears of the tree's.
    let note = w.v.disk.path().join("notes.txt");
    let vd = w.v.dir.path().to_path_buf();
    let n2 = note.clone();
    let local = tokio::task::spawn_blocking(move || {
        let c = drive_local::Client::connect_in(&vd, "studio").unwrap();
        let watch = c.watch("Scratch:notes.txt").unwrap();
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(&n2, b"bridge three times now").unwrap();
        watch.recv_timeout(Duration::from_secs(10))
    })
    .await
    .unwrap();
    assert!(
        matches!(local, Some(Event::Changed { size: 22, .. })),
        "{local:?}"
    );

    let songs = tree::mkdir(&w.v.a.files, None, "Songs").unwrap();
    let fid = tree::create_file(&w.v.a.files, Some(songs), "chart.pdf").unwrap();
    tree::set_content(&w.v.a.files, fid, 4, &"aa".repeat(32)).unwrap();
    w.v.a.commit_files();
    let bf = w.b.a.clone();
    wait_until("the tree reaches Battleship", move || {
        tree::resolve(&bf.files, "Songs/chart.pdf")
            .flatten()
            .is_some()
    })
    .await;
    let bd = w.b.dir.path().to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let remote = tokio::task::spawn_blocking(move || {
        let c = drive_local::Client::connect_in(&bd, "studio").unwrap();
        let watch = c.watch("drive:Songs/chart.pdf").unwrap();
        tx.send(()).unwrap();
        watch.recv_timeout(Duration::from_secs(15))
    });
    tokio::task::spawn_blocking(move || rx.recv().unwrap())
        .await
        .unwrap();
    tree::set_content(&w.v.a.files, fid, 5, &"bb".repeat(32)).unwrap();
    w.v.a.commit_files();
    let got = remote.await.unwrap();
    assert!(
        matches!(&got, Some(Event::Changed { size: 5, hash: Some(h), .. }) if *h == "bb".repeat(32)),
        "{got:?}"
    );
}

/// `ORG/NAME`: another org's project whose part is lent from this one's
/// location (a church's song with its stems on Voyager, drive#52).
#[tokio::test(flavor = "multi_thread")]
async fn warming_another_orgs_project_takes_its_parts_on_this_orgs_computers() {
    let w = world().await;
    let mine =
        w.v.a
            .space_id
            .strip_suffix("/drive:space")
            .unwrap()
            .to_string();
    let church = w.v.a.drive.open("church/drive:space").await;
    w.v.a.drive.synced("church/drive:space").await;
    let p = projects::add_project(&church, "Amazing Grace", "MusicRecording").unwrap();
    let part = projects::add_part_in(&church, &p, "Kits", &mine, &w.loc.id, "Kits").unwrap();
    // A part on some other org's computer: not this device's to warm.
    projects::add_part_in(&church, &p, "Video", "editors", "their-disk", "").unwrap();
    w.v.a.drive.commit("church/drive:space");
    projects::lend(
        &w.v.a.space,
        &projects::Lend {
            org: "church".into(),
            project: p.clone(),
            part,
            location: w.loc.id.clone(),
            path: "Kits".into(),
        },
    )
    .unwrap();
    w.v.a.commit_space();

    let ask = |project: &str| drive_local::Warm {
        project: Some(project.into()),
        ..Default::default()
    };
    // Battleship's copies of both registries catch up.
    let mut got = Vec::new();
    for _ in 0..100 {
        got = match super::warm::expand(&w.b.apps, &ask("church/Amazing Grace")).await {
            Ok(v) => v.into_iter().map(|(label, _)| label).collect(),
            Err(_) => Vec::new(),
        };
        got.sort();
        if got.len() == 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(got, ["Scratch:Kits/kick.wav", "Scratch:Kits/snare.wav"]);
    assert!(
        super::warm::expand(&w.b.apps, &ask("church/No Such Song"))
            .await
            .is_err()
    );
}

/// A project's part in the Drive tree (an app's uploads) warms that folder
/// of the tree (drive#54).
#[tokio::test(flavor = "multi_thread")]
async fn warming_a_project_takes_its_drive_tree_parts() {
    let w = world().await;
    let songs = tree::mkdir(&w.v.a.files, None, "Uploads").unwrap();
    let ag = tree::mkdir(&w.v.a.files, Some(songs), "Amazing Grace").unwrap();
    let chart = tree::create_file(&w.v.a.files, Some(ag), "chart.pdf").unwrap();
    tree::set_content(&w.v.a.files, chart, 3, &"a".repeat(64)).unwrap();
    let other = tree::create_file(&w.v.a.files, Some(songs), "elsewhere.pdf").unwrap();
    tree::set_content(&w.v.a.files, other, 3, &"b".repeat(64)).unwrap();
    w.v.a.commit_files();
    let p = projects::add_project(&w.v.a.space, "Amazing Grace", "MusicRecording").unwrap();
    projects::add_part(
        &w.v.a.space,
        &p,
        "Charts",
        projects::TREE,
        "Uploads/Amazing Grace",
    )
    .unwrap();
    projects::add_part(&w.v.a.space, &p, "Kits", &w.loc.id, "Kits").unwrap();
    w.v.a.commit_space();
    let got: Vec<String> = super::warm::expand(
        &w.v.apps,
        &drive_local::Warm {
            project: Some("Amazing Grace".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap()
    .into_iter()
    .map(|(label, _)| label)
    .collect();
    let mut got = got;
    got.sort();
    assert_eq!(
        got,
        [
            "Scratch:Kits/kick.wav",
            "Scratch:Kits/snare.wav",
            "drive:Uploads/Amazing Grace/chart.pdf"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unpinning_keeps_bytes_other_files_and_apps_still_need() {
    let (url, _node) = node().await;
    let d = device(&url, "dev-1", "Voyager").await;
    d.a.cfg.lock().unwrap().allow_evict = true;
    let src = d.disk.path().join("take.wav");
    std::fs::write(&src, pattern(4096, 7)).unwrap();
    let folder = tree::mkdir(&d.a.files, None, "Live").unwrap();
    let a = d.a.put(&src, None, "a.wav").await.unwrap();
    let b = d.a.put(&src, Some(folder), "b.wav").await.unwrap();
    assert_eq!(a.hash, b.hash);
    let h = a.hash.clone();
    // A storage holds them, so unpinning may let the bytes go.
    space::set_held(&d.a.space, "storage-1", &h, Some("stored")).unwrap();
    d.a.pin(&a, true).await.unwrap();
    d.a.pin(&b, true).await.unwrap();

    // `b` is still pinned: its bytes stay.
    d.a.pin(&a, false).await.unwrap();
    assert!(d.a.is_cached(&h), "another pinned file has the same bytes");

    // An app holds them: they stay.
    d.a.leases.open(7, "studio");
    d.a.leases.hold(
        7,
        leases::Item {
            target: "drive:b.wav".into(),
            path: d.a.cache_path(&h).unwrap(),
            hash: Some(h.clone()),
            size: 4096,
            how: How::Cached,
            why: "open".into(),
            since: 0,
        },
    );
    d.a.pin(&b, false).await.unwrap();
    assert!(d.a.is_cached(&h), "an app holds the bytes");
    d.a.leases.end(7);

    // In an active folder: they stay.
    space::set_active(&d.a.space, "dev-1", "Live", true).unwrap();
    d.a.pin(&b, false).await.unwrap();
    assert!(d.a.is_cached(&h), "the file is in an active folder");

    // Wanted by nothing: they go.
    space::set_active(&d.a.space, "dev-1", "Live", false).unwrap();
    d.a.pin(&b, false).await.unwrap();
    assert!(!d.a.is_cached(&h));
}

#[tokio::test(flavor = "multi_thread")]
async fn fetching_a_blob_leaves_an_apps_partial_alone() {
    let (url, _node) = node().await;
    let d = device(&url, "dev-1", "Voyager").await;
    let src = d.disk.path().join("take.wav");
    std::fs::write(&src, pattern(4096, 9)).unwrap();
    let e = d.a.put(&src, None, "take.wav").await.unwrap();
    std::fs::remove_file(d.a.cache_path(&e.hash).unwrap()).unwrap();
    // An app's resumable fetch of the same blob is half done.
    let part = d.a.cache_path(&e.hash).unwrap().with_extension("part");
    std::fs::write(&part, b"half").unwrap();
    let got = d.a.fetch_once(&e.hash).await.unwrap();
    assert_eq!(std::fs::read(got).unwrap(), pattern(4096, 9));
    assert_eq!(
        std::fs::read(&part).unwrap(),
        b"half",
        "the partial is the app's"
    );
}

/// A file bigger than a few pieces goes up to the node and comes back
/// through the cache a piece at a time (drive#218: both were read whole
/// into memory, twice over), the same bytes, with no temp file left.
#[tokio::test(flavor = "multi_thread")]
async fn a_big_file_goes_up_and_comes_back_a_piece_at_a_time() {
    let (url, _node) = node().await;
    let d = device(&url, "dev-1", "Voyager").await;
    let src = d.disk.path().join("long take.wav");
    let bytes = pattern(9 << 20, 3);
    std::fs::write(&src, &bytes).unwrap();
    let e = d.a.put(&src, None, "long take.wav").await.unwrap();
    assert_eq!(e.hash, drive_files::hash::of_bytes(&bytes));
    assert_eq!(e.size, bytes.len() as u64);
    let cached = d.a.cache_path(&e.hash).unwrap();
    assert_eq!(std::fs::read(&cached).unwrap(), bytes);
    // From the node this time.
    std::fs::remove_file(&cached).unwrap();
    let got = d.a.fetch_once(&e.hash).await.unwrap();
    assert_eq!(std::fs::read(got).unwrap(), bytes);
    let temps: Vec<_> = std::fs::read_dir(cached.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(temps.is_empty(), "no temp file stays: {temps:?}");
}

#[test]
fn concurrent_atomic_writes_each_land_whole() {
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("blob");
    let writers: Vec<_> = (0..8u8)
        .map(|i| {
            let dest = dest.clone();
            std::thread::spawn(move || crate::agent::write_atomic(&dest, &pattern(1 << 20, i)))
        })
        .collect();
    for w in writers {
        w.join().unwrap().unwrap();
    }
    let got = std::fs::read(&dest).unwrap();
    assert!(
        (0..8u8).any(|i| got == pattern(1 << 20, i)),
        "one writer's bytes, whole"
    );
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        1,
        "no temp files left"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_sandboxed_extension_reaches_the_tree_through_a_socket_in_its_container() {
    let (url, _node) = node().await;
    let d = device(&url, "mac", "Mac").await;
    // The app group's container, as the macOS extension sees it.
    let group = tempfile::tempdir().unwrap();
    d.apps.a.cfg.lock().unwrap().apps.sockets_in = vec![group.path().to_path_buf()];
    serve(d.apps.clone()).await.unwrap();
    let sock = group.path().join(drive_local::SOCKET);
    #[cfg(unix)]
    assert_eq!(mode_of(&sock), 0o600);
    let staging = group.path().join("staging");
    let src = d.disk.path().join("take.wav");
    std::fs::write(&src, b"a take").unwrap();
    tokio::task::spawn_blocking(move || {
        drive_fileprovider::connect(&sock).unwrap();
        let call = |req: serde_json::Value| -> serde_json::Value {
            serde_json::from_str(&drive_fileprovider::call(&req.to_string()).unwrap()).unwrap()
        };
        let folder = call(serde_json::json!({ "op": "fp_create", "parent": "root", "name": "Songs", "dir": true }));
        let file = call(serde_json::json!({
            "op": "fp_create", "parent": folder["id"], "name": "take.wav", "from": src
        }));
        let page = call(serde_json::json!({ "op": "fp_list", "parent": folder["id"] }));
        assert_eq!(page["items"][0]["name"], "take.wav");
        let anchor = call(serde_json::json!({ "op": "fp_anchor" }))["anchor"].clone();
        call(serde_json::json!({ "op": "fp_modify", "item": file["id"], "name": "final.wav" }));
        let changes = call(serde_json::json!({ "op": "fp_changes", "anchor": anchor }));
        assert_eq!(changes["updated"][0]["name"], "final.wav");
        let got = call(serde_json::json!({ "op": "fp_fetch", "item": file["id"], "into": staging }));
        assert_eq!(std::fs::read(got["path"].as_str().unwrap()).unwrap(), b"a take");
        let err = drive_fileprovider::call(&serde_json::json!({ "op": "fp_item", "item": "nope" }).to_string());
        assert!(err.unwrap_err().contains("no item"));
    })
    .await
    .unwrap();
}

/// Media in a location is hashed ahead of the node's first ask (audio and
/// video of at least 8 MiB, once), and let go when its file goes.
#[tokio::test]
async fn media_is_hashed_ahead_once_and_let_go_when_gone() {
    let (url, _node) = node().await;
    let v = device(&url, "voyager", "Voyager").await;
    let d = v.disk.path();
    std::fs::write(d.join("take.wav"), pattern(9 << 20, 1)).unwrap();
    std::fs::write(d.join("kick.wav"), pattern(40_000, 2)).unwrap();
    std::fs::write(d.join("notes.txt"), pattern(9 << 20, 3)).unwrap();
    let loc = v.a.add_location("Scratch", d).unwrap();
    v.a.index_location(&loc).await.unwrap();
    let first = v.a.hash_ahead(50).await;
    assert_eq!((first.files, first.bytes, first.failed), (1, 9 << 20, 0));
    assert_eq!(v.a.hash_ahead(50).await.files, 0, "hashed once");
    std::fs::remove_file(d.join("take.wav")).unwrap();
    assert_eq!(v.a.prune_served().await.paths, 1);
}

/// What a share link shows is hashed ahead too, whatever its kind and
/// size; what is beside it is not, nor what a link that ran out showed.
#[tokio::test]
async fn what_a_share_link_shows_is_hashed_ahead_whatever_its_kind() {
    let (url, _node) = node().await;
    let v = device(&url, "voyager", "Voyager").await;
    let d = v.disk.path();
    std::fs::create_dir_all(d.join("Send")).unwrap();
    std::fs::write(d.join("Send/session.zip"), pattern(40_000, 1)).unwrap();
    std::fs::write(d.join("Send/cover.png"), pattern(20_000, 2)).unwrap();
    std::fs::write(d.join("archive.zip"), pattern(40_000, 3)).unwrap();
    let loc = v.a.add_location("Scratch", d).unwrap();
    v.a.index_location(&loc).await.unwrap();
    let song = projects::add_project(&v.a.space, "Song A", "MusicRecording").unwrap();
    projects::add_part(&v.a.space, &song, "Send", &loc.id, "Send").unwrap();
    assert_eq!(v.a.hash_ahead(50).await.files, 0, "no link yet");

    let token = "11111111-1111-4111-8111-111111111111";
    projects::add_share(&v.a.space, token, &song, &[], "t").unwrap();
    // The limit is the media's: a link's files are all hashed.
    let got = v.a.hash_ahead(0).await;
    assert_eq!((got.files, got.bytes, got.failed), (2, 60_000, 0));
    assert_eq!(v.a.hash_ahead(50).await.files, 0, "hashed once");

    let ran_out = projects::Grant {
        level: projects::Level::View,
        person: String::new(),
        expires: 1,
        download: true,
    };
    projects::add_share_grant(&v.a.space, token, &song, &[], "t", &ran_out).unwrap();
    std::fs::write(d.join("Send/later.zip"), pattern(30_000, 4)).unwrap();
    v.a.index_location(&loc).await.unwrap();
    assert_eq!(v.a.hash_ahead(50).await.files, 0);
}

/// A file saved on Voyager through write-back: Voyager has not sent its
/// bytes to the node yet, so Voyager is the only one with them.
async fn saved_on_voyager_only(w: &World, name: &str, bytes: &[u8]) -> String {
    let src = w.v.disk.path().join(name);
    std::fs::write(&src, bytes).unwrap();
    let id = tree::create_file(&w.v.a.files, None, name).unwrap();
    let (h, size) = w.v.a.write_back(id, &src).await.unwrap();
    tree::set_content(&w.v.a.files, id, size, &h).unwrap();
    w.v.a.commit_files();
    assert!(w.v.a.pending.has(&h), "queued for the node, never sent");
    let (ba, h2, n) = (w.b.a.clone(), h.clone(), name.to_string());
    wait_until(
        "Battleship sees the file and Voyager holding it",
        move || {
            tree::lookup(&ba.files, None, &n).is_some_and(|e| e.hash == h2)
                && !space::holders(&ba.space, &h2).is_empty()
        },
    )
    .await;
    let on_node = reqwest::get(format!("{}/blobs/{h}", w.url)).await.unwrap();
    assert!(!on_node.status().is_success(), "the node has no copy");
    h
}

/// A port nothing listens on.
fn closed_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// drive#37: a blob only the device that saved it has (write-back, the
/// node never reached) comes to another device from that device over
/// iroh, checked against its hash: once however many ask at once (the
/// mount, a pin, placement), and through the mount itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_blob_only_its_saving_device_has_comes_from_that_device() {
    let w = world().await;
    let take = pattern(2_000_000, 7);
    let h = saved_on_voyager_only(&w, "new take.wav", &take).await;
    // Battleship cannot reach the node at all from here on.
    w.b.a.cfg.lock().unwrap().node = format!("ws://127.0.0.1:{}/sync", closed_port());

    let asks: Vec<_> = (0..4)
        .map(|_| {
            let (a, h) = (w.b.a.clone(), h.clone());
            tokio::spawn(async move { a.fetch_once(&h).await })
        })
        .collect();
    for ask in asks {
        let got = ask.await.unwrap().expect("fetched from Voyager");
        assert_eq!(std::fs::read(got).unwrap(), take);
    }
    assert!(
        space::holders(&w.b.a.space, &h)
            .iter()
            .any(|(who, how)| who == "battleship" && how == "local"),
        "Battleship holds it now"
    );

    // The same through Battleship's mount.
    #[cfg(all(target_os = "linux", feature = "mount"))]
    if std::path::Path::new("/dev/fuse").exists() {
        let mix = pattern(1_500_000, 8);
        saved_on_voyager_only(&w, "new mix.wav", &mix).await;
        let fs = crate::fs::DriveFs::new(w.b.a.clone(), tokio::runtime::Handle::current())
            .with_deadlines(crate::deadline::Deadlines {
                look: Duration::from_secs(2),
                data: Duration::from_secs(20),
                keep: Duration::from_secs(2),
            });
        let mnt = tempfile::tempdir().unwrap();
        let mut config = fuser::Config::default();
        config.mount_options = vec![fuser::MountOption::FSName("drive-from-devices-test".into())];
        config.n_threads = Some(2);
        if let Ok(session) = fuser::spawn_mount(fs, mnt.path(), &config) {
            let path = mnt.path().join("new mix.wav");
            let read = tokio::task::spawn_blocking(move || std::fs::read(path))
                .await
                .unwrap();
            drop(session);
            assert_eq!(read.map_err(|e| e.raw_os_error()), Ok(mix));
        }
    }
}

// ── drive#37: another device's files by range, straight from it ──────────

/// Battleship's Devices folder, as the mount has it.
#[cfg(feature = "mount")]
fn devices_fs(w: &World, direct_wait: Duration) -> Arc<crate::devices::DevicesFs> {
    let view = Arc::new(std::sync::RwLock::new(crate::view::View::default()));
    crate::daemon::refresh_devices(&w.b.a, &view);
    Arc::new(
        crate::devices::DevicesFs::new(
            w.b.a.clone(),
            view,
            tokio::runtime::Handle::current(),
            0,
            Vec::new(),
        )
        .with_direct_wait(direct_wait),
    )
}

/// Voyager's disk holding `rel` of its scratch disk, as browsing names it,
/// and `rel` under that disk.
fn voyager_root(w: &World, rel: &str) -> (drive_proto::Root, String) {
    let file = w.v.disk.path().join(rel);
    let root =
        w.v.a
            .browse_roots()
            .into_iter()
            .filter(|r| file.starts_with(&r.mount))
            .max_by_key(|r| r.mount.len())
            .expect("a root over the temp folder");
    let under = file
        .strip_prefix(&root.mount)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    (root, under)
}

fn dir_entry(path: &Path) -> drive_proto::DirEntry {
    let m = std::fs::metadata(path).unwrap();
    drive_proto::DirEntry {
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        dir: false,
        size: m.len(),
        mtime: m
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64,
        link: false,
    }
}

/// Both devices as their daemons are to the node: each says it is here
/// (its presence: protocol 4 with `provide`), and Voyager is the agent the
/// node asks for its files (`/browse`, `/fetch`).
async fn agents_on(w: &World) {
    w.b.a.announce();
    w.v.a.announce();
    let a = w.v.a.clone();
    let mut events = a.drive.events();
    a.drive.register_agent("home", "voyager");
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(drive_native::Event::Fetch {
                    req,
                    location,
                    path,
                }) => {
                    let r = a.answer_fetch(&location, &path).await;
                    a.drive.fetched(req, r);
                }
                Ok(drive_native::Event::Browse { req, ask }) => {
                    let r = a.answer_browse(ask).await;
                    a.drive.browsed(req, r);
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                _ => {}
            }
        }
    });
    let b = w.b.a.clone();
    wait_until(
        "Battleship sees Voyager here, speaking 4 with provide",
        move || b.direct_to("voyager").is_some(),
    )
    .await;
}

/// Voyager's agent says nothing of what it speaks (version 3), and
/// Battleship sees it so.
async fn voyager_speaks_version_3(w: &World) {
    w.v.a.drive.set_presence(
        &w.v.a.space_id,
        serde_json::json!({ "hue": 175, "data": { "device": "voyager", "agent": true } })
            .to_string(),
    );
    let b = w.b.a.clone();
    wait_until("Battleship sees Voyager as version 3", move || {
        b.speaking("voyager").is_some_and(|s| s.version == 3)
    })
    .await;
    assert!(w.b.a.direct_to("voyager").is_none());
}

async fn hashed_on_voyager(w: &World, rel: &str) -> bool {
    let file = std::fs::canonicalize(w.v.disk.path().join(rel)).unwrap();
    w.v.a.provider.get().unwrap().hashed(&file).await
}

/// A ranged read of another device's disk file and of its location's
/// file comes straight from that device over iroh: the node cannot even
/// be reached.
#[cfg(feature = "mount")]
#[tokio::test(flavor = "multi_thread")]
async fn a_device_s_file_is_read_by_range_straight_from_it() {
    let w = world().await;
    agents_on(&w).await;
    w.b.a.sync_indexes().await;
    let entry =
        w.b.a
            .index_entry(&w.loc.id, "Mixes/take.wav")
            .await
            .expect("Battleship knows Voyager's index");
    // From here on the node is out of reach.
    w.b.a.cfg.lock().unwrap().node = format!("ws://127.0.0.1:{}/sync", closed_port());
    let fs = devices_fs(&w, Duration::from_secs(20));
    let take = pattern(3_000_000, 1);
    let (root, rel) = voyager_root(&w, "Mixes/take.wav");
    let de = dir_entry(&w.v.disk.path().join("Mixes/take.wav"));
    let (f, loc) = (fs.clone(), w.loc.clone());
    let (disk_mid, disk_start, loc_mid, past) = tokio::task::spawn_blocking(move || {
        (
            f.read_disk("voyager", &root, &rel, &de, 1_500_000, 1 << 20),
            f.read_disk("voyager", &root, &rel, &de, 0, 4096),
            f.read_entry(&loc, &entry, 2_000_000, 1 << 20),
            f.read_entry(&loc, &entry, 3_000_000, 4096),
        )
    })
    .await
    .unwrap();
    assert_eq!(disk_mid.unwrap(), take[1_500_000..1_500_000 + (1 << 20)]);
    assert_eq!(disk_start.unwrap(), take[..4096]);
    assert_eq!(loc_mid.unwrap(), take[2_000_000..]);
    assert_eq!(past.unwrap(), Vec::<u8>::new());
    assert!(hashed_on_voyager(&w, "Mixes/take.wav").await);
    // Nothing was brought here whole.
    assert!(
        !w.b.a
            .remote_copy(
                &w.loc,
                &w.b.a
                    .index_entry(&w.loc.id, "Mixes/take.wav")
                    .await
                    .unwrap()
            )
            .unwrap()
            .exists()
    );
}

/// Voyager says it can be read directly but its endpoint is gone: the
/// read falls back to the node (which has Voyager's websocket) in time.
#[cfg(feature = "mount")]
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_cannot_be_reached_directly_is_read_through_the_node() {
    let w = world().await;
    agents_on(&w).await;
    w.v.a.provider.get().unwrap().shutdown().await;
    let fs = devices_fs(&w, Duration::from_secs(3));
    let take = pattern(3_000_000, 1);
    let (root, rel) = voyager_root(&w, "Mixes/take.wav");
    let de = dir_entry(&w.v.disk.path().join("Mixes/take.wav"));
    let f = fs.clone();
    let started = Instant::now();
    let (first, again) = tokio::task::spawn_blocking(move || {
        (
            f.read_disk("voyager", &root, &rel, &de, 1_000_000, 65536),
            // The direct path is not tried again for a while.
            f.read_disk("voyager", &root, &rel, &de, 2_900_000, 200_000),
        )
    })
    .await
    .unwrap();
    assert_eq!(first.unwrap(), take[1_000_000..1_065_536]);
    assert_eq!(again.unwrap(), take[2_900_000..]);
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "{:?}",
        started.elapsed()
    );
}

/// An agent of version 3 (it never said what it speaks) is read through
/// the node, never asked directly.
#[cfg(feature = "mount")]
#[tokio::test(flavor = "multi_thread")]
async fn a_version_3_device_is_read_through_the_node() {
    let w = world().await;
    agents_on(&w).await;
    voyager_speaks_version_3(&w).await;
    let fs = devices_fs(&w, Duration::from_secs(20));
    let take = pattern(3_000_000, 1);
    let (root, rel) = voyager_root(&w, "Mixes/take.wav");
    let de = dir_entry(&w.v.disk.path().join("Mixes/take.wav"));
    let f = fs.clone();
    let got = tokio::task::spawn_blocking(move || {
        f.read_disk("voyager", &root, &rel, &de, 500_000, 100_000)
    })
    .await
    .unwrap();
    assert_eq!(got.unwrap(), take[500_000..600_000]);
    assert!(
        !hashed_on_voyager(&w, "Mixes/take.wav").await,
        "never asked over iroh"
    );
}

/// Battleship, a storage server, mirrors Scratch: a take left part-copied
/// by a pass before is resumed where it stopped, not copied again.
async fn mirror_resumes(w: &World) -> Done {
    w.b.a.sync_indexes().await;
    let e =
        w.b.a
            .index_entry(&w.loc.id, "Mixes/take.wav")
            .await
            .unwrap();
    let take = pattern(3_000_000, 1);
    let part =
        w.b.a
            .dir
            .join("mirror-part")
            .join(&w.loc.id)
            .join(format!("Mixes/take.wav.{}-{}.part", e.size, e.mtime));
    std::fs::create_dir_all(part.parent().unwrap()).unwrap();
    std::fs::write(&part, &take[..1_200_000]).unwrap();
    let mut done = crate::placement::Done::default();
    w.b.a.mirror_with(&mut done, || 0).await;
    assert_eq!(done.mirrored, 0);
    assert_eq!(std::fs::read(&part).unwrap(), &take[..1_200_000]);
    // Whatever room this machine's temp folder has.
    w.b.a.mirror_with(&mut done, || u64::MAX).await;
    let mirror = w.b.a.dir.join("mirror").join(&w.loc.id);
    assert_eq!(std::fs::read(mirror.join("Mixes/take.wav")).unwrap(), take);
    assert_eq!(
        std::fs::read(mirror.join("Kits/kick.wav")).unwrap(),
        pattern(40_000, 2)
    );
    assert_eq!(
        std::fs::read(mirror.join("notes.txt")).unwrap(),
        b"bridge twice"
    );
    assert!(!part.exists(), "the partial became the copy");
    assert_eq!(done.mirrored, 4);
    assert_eq!(done.resumed, 1_200_000);
    done
}

type Done = crate::placement::Done;

#[tokio::test(flavor = "multi_thread")]
async fn a_mirror_resumes_a_partial_file_straight_from_its_computer() {
    let w = world().await;
    agents_on(&w).await;
    mirror_resumes(&w).await;
    assert!(hashed_on_voyager(&w, "Mixes/take.wav").await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mirror_resumes_a_partial_file_from_the_node_for_a_version_3_device() {
    let w = world().await;
    agents_on(&w).await;
    voyager_speaks_version_3(&w).await;
    mirror_resumes(&w).await;
    assert!(!hashed_on_voyager(&w, "Mixes/take.wav").await);
}

/// Voyager's index as it is now, on Battleship at once (a later one is
/// fetched only once it is a minute newer).
async fn hand_over_index(w: &World) {
    w.v.a.index_location(&w.loc).await.unwrap();
    let from = w.v.a.index_db.db().await.unwrap();
    let index = from.load(&w.loc.id).await.unwrap().unwrap();
    let to = w.b.a.index_db.db().await.unwrap();
    to.put(&index).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mirror_takes_a_changed_file_of_the_same_size() {
    let w = world().await;
    agents_on(&w).await;
    let mut done = Done::default();
    w.b.a.mirror_with(&mut done, || u64::MAX).await;
    assert_eq!((done.mirrored, done.failed), (4, 0));
    let copy = w.b.a.dir.join("mirror").join(&w.loc.id).join("notes.txt");
    assert_eq!(std::fs::read(&copy).unwrap(), b"bridge twice");
    // Mirrored by an older version: the time is that of the copying.
    std::fs::File::options()
        .write(true)
        .open(&copy)
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();
    let mut done = Done::default();
    w.b.a.mirror_with(&mut done, || u64::MAX).await;
    assert_eq!((done.mirrored, done.failed), (0, 0), "it holds the same");

    std::fs::write(w.v.disk.path().join("notes.txt"), b"BRIDGE TWICE").unwrap();
    hand_over_index(&w).await;
    let mut done = Done::default();
    w.b.a.mirror_with(&mut done, || u64::MAX).await;
    assert_eq!((done.mirrored, done.failed), (1, 0));
    assert_eq!(std::fs::read(&copy).unwrap(), b"BRIDGE TWICE");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_cannot_be_mirrored_does_not_stop_the_ones_after_it() {
    let w = world().await;
    agents_on(&w).await;
    // Gone since it was indexed; the first of them all by path.
    std::fs::remove_file(w.v.disk.path().join("Kits/kick.wav")).unwrap();
    let mut done = Done::default();
    w.b.a.mirror_with(&mut done, || u64::MAX).await;
    assert_eq!((done.mirrored, done.failed), (3, 1));
    let mirror = w.b.a.dir.join("mirror").join(&w.loc.id);
    assert!(!mirror.join("Kits/kick.wav").exists());
    assert_eq!(
        std::fs::read(mirror.join("notes.txt")).unwrap(),
        b"bridge twice"
    );
}

/// A storage server keeps no copy of what stays on its computer, though
/// the node would stream it.
#[tokio::test(flavor = "multi_thread")]
async fn what_stays_on_its_computer_is_not_mirrored() {
    let w = world().await;
    agents_on(&w).await;
    let server = &w.b.a;
    server.sync_indexes().await;
    let e = server.index_entry(&w.loc.id, "notes.txt").await.unwrap();
    space::set_stay_home(&server.space, &w.loc.id).unwrap();
    server.commit_space();
    let mut done = Done::default();
    server.mirror_with(&mut done, || u64::MAX).await;
    assert_eq!((done.mirrored, done.failed, done.no_room), (0, 0, 0));
    // Marked while a pass is under way.
    let part = server.dir.join("mirror-part").join("notes.txt.part");
    let why = server.mirror_copy(&w.loc, &e, &part).await.unwrap_err();
    assert_eq!(why, crate::stay_home::STAYS);
    for kept in ["mirror", "mirror-part"] {
        assert!(!server.dir.join(kept).exists(), "{kept}");
    }
    let mirrors = space::locations(&server.space);
    assert!(mirrors.iter().all(|l| l.mirror_of.is_empty()));
}
