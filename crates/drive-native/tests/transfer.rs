//! Files from a device over iroh, through a node (docs/transfer.md): a
//! node in this process with an endpoint of its own, and a device whose
//! agent serves a folder with `drive_transfer::Provider`, its endpoint in
//! the registry. Browsed files and location files stream from it by the
//! ranges HTTP clients ask for; a whole `/fetch` is kept on the node.

use std::sync::Arc;
use std::time::Duration;

use drive_native::{Drive, Event};
use drive_proto::{Browse, Browsed};
use drive_transfer::{Provider, Settings};

fn local() -> Settings {
    Settings {
        relay: None,
        local_only: true,
    }
}

async fn node() -> (String, tempfile::TempDir) {
    let data = tempfile::tempdir().unwrap();
    let opts = drive_node::Options {
        no_backfill: true,
        iroh: local(),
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

fn noise(n: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// Whether `file` takes long to hash: until its folder has a `go` in it.
fn is_slow(file: &std::path::Path) -> bool {
    file.file_name()
        .is_some_and(|n| n.to_string_lossy().starts_with("slow"))
        && !file.with_file_name("go").exists()
}

/// A device serving `folder` (as its root `/Volumes/dev-drive`, and as
/// the location `loc-1`).
async fn device(
    url: &str,
    dir: &std::path::Path,
    folder: std::path::PathBuf,
) -> (Drive, Arc<Provider>, Arc<std::sync::atomic::AtomicUsize>) {
    let d = Drive::connect(
        &format!("{}/sync", url.replace("http", "ws")),
        "Voyager",
        dir,
    )
    .await;
    let space = drive_files::space_doc("home");
    let reg = d.open(&space).await;
    d.synced(&space).await;
    drive_files::space::add_device(
        &reg,
        &drive_files::space::Device {
            id: "voyager".into(),
            name: "Voyager".into(),
            kind: "laptop".into(),
            os: "macos".into(),
            roles: vec!["client".into()],
            approved_by: String::new(),
            added: 0,
        },
    )
    .unwrap();
    drive_files::space::add_location(
        &reg,
        &drive_files::space::Location {
            id: "loc-1".into(),
            name: "Memos".into(),
            device: "voyager".into(),
            path: folder.to_string_lossy().into_owned(),
            volume: "/".into(),
            storage: String::new(),
            mirror_of: String::new(),
            index: String::new(),
            files: 0,
            bytes: 0,
            built: 0,
        },
    )
    .unwrap();
    // As the agent: only the registry's node and devices get in.
    let doc = reg.clone();
    let allow: drive_transfer::Allow =
        Arc::new(move |id| drive_files::space::allowed_endpoints(&doc).contains(&id.to_string()));
    let p = Arc::new(
        Provider::start(&dir.join("transfer"), &local(), allow)
            .await
            .unwrap(),
    );
    drive_files::space::set_endpoint(
        &reg,
        "voyager",
        &p.id().to_string(),
        &drive_transfer::addr_to_string(&p.addr()),
    )
    .unwrap();
    d.commit(&space);
    d.register_agent("home", "voyager");
    let mut events = d.events();
    let (answer, prov) = (d.clone(), p.clone());
    let fresh_asks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let asked_fresh = fresh_asks.clone();
    tokio::spawn(async move {
        while let Ok(ev) = events.recv().await {
            if let Event::Browse { req, ask } = ev {
                let file = match &ask {
                    Browse::Provide { root, path } | Browse::ProvideFresh { root, path }
                        if root == "/Volumes/dev-drive" =>
                    {
                        Some(folder.join(path))
                    }
                    Browse::ProvideLocation { location, path }
                    | Browse::ProvideLocationFresh { location, path }
                        if location == "loc-1" =>
                    {
                        Some(folder.join(path))
                    }
                    _ => None,
                };
                let fresh = matches!(
                    ask,
                    Browse::ProvideFresh { .. } | Browse::ProvideLocationFresh { .. }
                );
                if fresh {
                    asked_fresh.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                while file.as_deref().is_some_and(is_slow) {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                let got = match &file {
                    Some(f) if fresh => Some(prov.provide_fresh(f).await),
                    Some(f) => Some(prov.provide(f).await),
                    None => None,
                };
                let r = match got {
                    Some(got) => got.map(|got| {
                        Browsed::Provided(drive_proto::Provided {
                            hash: got.hash,
                            size: got.size,
                            mtime: got.mtime,
                            endpoint: drive_transfer::addr_to_string(&prov.addr()),
                        })
                    }),
                    None => Err("no such file or folder".into()),
                };
                answer.browsed(req, r);
            }
        }
    });
    // The node names its endpoint in the registry once the agent is in.
    for _ in 0..50 {
        if !drive_files::space::node_endpoints(&reg).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!drive_files::space::node_endpoints(&reg).is_empty());
    (d, p, fresh_asks)
}

async fn get(url: String, range: Option<&str>) -> (u16, reqwest::header::HeaderMap, Vec<u8>) {
    let mut r = reqwest::Client::new().get(url);
    if let Some(h) = range {
        r = r.header("range", h);
    }
    let r = r.send().await.unwrap();
    let (st, h) = (r.status().as_u16(), r.headers().clone());
    (st, h, r.bytes().await.unwrap().to_vec())
}

#[tokio::test]
async fn ranges_stream_from_the_device_over_iroh() {
    let (url, _data) = node().await;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Memos");
    std::fs::create_dir_all(&folder).unwrap();
    let take = noise(3_000_017);
    std::fs::write(folder.join("take.wav"), &take).unwrap();
    let (_d, _p, _) = device(&url, dir.path(), folder.clone()).await;
    let hash = blake3_hex(&take);

    // Browsing: whole, then ranges (seeking).
    let base = format!("{url}/browse/home/voyager/file?root=%2FVolumes%2Fdev-drive&path=take.wav");
    let (st, h, body) = get(base.clone(), None).await;
    assert_eq!(st, 200);
    assert_eq!(h["content-type"], "audio/wav");
    assert_eq!(h["content-security-policy"], "sandbox");
    assert_eq!(h["content-length"], take.len().to_string().as_str());
    assert!(body == take);
    for (range, a, b) in [
        ("bytes=0-0", 0, 0),
        ("bytes=16383-16385", 16_383, 16_385),
        ("bytes=1000000-1999999", 1_000_000, 1_999_999),
        ("bytes=-10", take.len() - 10, take.len() - 1),
        ("bytes=2999990-", 2_999_990, take.len() - 1),
    ] {
        let (st, h, body) = get(base.clone(), Some(range)).await;
        assert_eq!(st, 206, "{range}");
        assert_eq!(
            h["content-range"],
            format!("bytes {a}-{b}/{}", take.len()).as_str()
        );
        assert!(body == take[a..=b], "{range}");
    }
    let (st, _, _) = get(base.clone(), Some("bytes=9999999-")).await;
    assert_eq!(st, 416);
    // Browsing keeps nothing on the node.
    let (st, _, _) = get(format!("{url}/blobs/{hash}"), None).await;
    assert_eq!(st, 404);

    // A location's file: a range streams, the whole file is kept.
    let fetch = format!("{url}/fetch/home/loc-1?path=take.wav");
    let (st, _, body) = get(fetch.clone(), Some("bytes=5-20")).await;
    assert_eq!(st, 206);
    assert!(body == take[5..=20]);
    let (st, _, body) = get(fetch.clone(), None).await;
    assert_eq!(st, 200);
    assert!(body == take);
    let mut kept = false;
    for _ in 0..50 {
        let (st, _, body) = get(format!("{url}/blobs/{hash}"), None).await;
        if st == 200 {
            assert!(body == take);
            kept = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(kept, "a whole fetch is kept on the node");
    // And then served from there, ranges too.
    let (st, _, body) = get(fetch, Some("bytes=100-199")).await;
    assert_eq!(st, 206);
    assert!(body == take[100..200]);

    // Outside what the device serves: refused, not served.
    let (st, _, _) = get(
        format!("{url}/browse/home/voyager/file?root=%2Fetc&path=passwd"),
        None,
    )
    .await;
    assert_eq!(st, 404);
}

/// A GET that may fail mid-body: the status, and the body if all of it came.
async fn try_get(url: String) -> (u16, Option<Vec<u8>>) {
    let r = reqwest::Client::new().get(url).send().await.unwrap();
    let st = r.status().as_u16();
    (st, r.bytes().await.ok().map(|b| b.to_vec()))
}

/// Protocol 4 / #38: a file changed in place, its size and time kept, is
/// still served under its old hash; the node's fetch fails verification,
/// and the next ask has the device (which can: it says `rehash`) hash it
/// again, once. Then it streams as it is now.
#[tokio::test]
async fn a_file_changed_in_place_is_hashed_again() {
    let (url, _data) = node().await;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Memos");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("take.wav");
    let before = noise(1_000_003);
    std::fs::write(&file, &before).unwrap();
    let (_d, _p, fresh_asks) = device(&url, dir.path(), folder.clone()).await;
    let base = format!("{url}/browse/home/voyager/file?root=%2FVolumes%2Fdev-drive&path=take.wav");
    let (st, body) = try_get(base.clone()).await;
    assert_eq!(st, 200);
    assert!(body.unwrap() == before);

    // Changed in place: same size, its time put back as it was.
    let mtime = std::fs::metadata(&file).unwrap().modified().unwrap();
    let mut after = before.clone();
    for b in after.iter_mut().take(300_000) {
        *b ^= 0x5a;
    }
    std::fs::write(&file, &after).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(mtime)
        .unwrap();

    // The old hash: what comes does not verify, so it never all comes.
    let (_, body) = try_get(base.clone()).await;
    assert!(
        body.as_ref().is_none_or(|b| *b != after),
        "nothing unverified passes"
    );
    assert_eq!(fresh_asks.load(std::sync::atomic::Ordering::SeqCst), 0);

    // Asked again: the device hashes it again, and it streams.
    let (st, body) = try_get(base.clone()).await;
    assert_eq!(st, 200);
    assert!(body.unwrap() == after, "the file as it is now");
    assert_eq!(fresh_asks.load(std::sync::atomic::Ordering::SeqCst), 1);
    // Once: an ask after that is a plain one (the new hash is good).
    let (st, body) = try_get(base).await;
    assert_eq!(st, 200);
    assert!(body.unwrap() == after);
    assert_eq!(fresh_asks.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// A shared file still being hashed on its computer (drive#290): the
/// link's page has its download wait, an ask says "not yet", and once it is
/// hashed it is ready and downloads.
#[tokio::test]
async fn a_shared_file_being_hashed_says_not_yet_and_then_downloads() {
    use drive_files::index::{IndexEntry, LocationIndex, encode};
    use drive_files::projects;
    let (url, _data) = node().await;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Memos");
    std::fs::create_dir_all(&folder).unwrap();
    let session = noise(300_007);
    std::fs::write(folder.join("slow.zip"), &session).unwrap();
    let (d, _p, _) = device(&url, dir.path(), folder.clone()).await;
    let index = LocationIndex {
        location: "loc-1".into(),
        root: String::new(),
        built: 1,
        entries: vec![IndexEntry {
            path: "slow.zip".into(),
            dir: false,
            size: session.len() as u64,
            mtime: 1,
            sampled: String::new(),
        }],
    };
    let put = reqwest::Client::new()
        .put(format!("{url}/index/home/loc-1"))
        .body(encode(&index))
        .send()
        .await
        .unwrap();
    assert!(put.status().is_success());
    let space = drive_files::space_doc("home");
    let reg = d.open(&space).await;
    let song = projects::add_project(&reg, "Song A", "MusicRecording").unwrap();
    let part = projects::add_part(&reg, &song, "Session", "loc-1", "").unwrap();
    let token = "11111111-1111-4111-8111-111111111111";
    projects::add_share(&reg, token, &song, &[], "t").unwrap();
    d.commit(&space);

    let link = format!("{url}/s/home/{token}");
    let mut page = String::new();
    for _ in 0..100 {
        let (st, _, body) = get(link.clone(), None).await;
        if st == 200 {
            page = String::from_utf8(body).unwrap();
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let file = format!("part={part}&path=slow.zip");
    let waits = format!("data-ready=\"/s/home/{token}/ready?{file}\"");
    assert!(page.contains(&waits), "{page}");

    let ready = format!("{link}/ready?{file}");
    let (st, _, _) = get(ready.clone(), None).await;
    assert_eq!(st, 202, "still being hashed");
    std::fs::write(folder.join("go"), b"").unwrap();
    let mut st = 202;
    for _ in 0..10 {
        if st == 202 {
            (st, _, _) = get(ready.clone(), None).await;
        }
    }
    assert_eq!(st, 200);
    let (st, _, body) = get(format!("{link}/file?{file}"), None).await;
    assert_eq!(st, 200);
    assert!(body == session);
}

fn blake3_hex(b: &[u8]) -> String {
    drive_transfer::Hash::new(b).to_hex().to_string()
}
