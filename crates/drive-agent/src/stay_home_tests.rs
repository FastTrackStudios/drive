use std::ffi::OsString;

use drive_transfer::Provider;

use super::*;
use crate::adopt::tests::{config, node, wait_until};

const SONG: &[u8] = b"the only take there is";

/// A computer with a folder it shows, one beside it, and an agent folder.
struct Computer {
    dir: tempfile::TempDir,
    disk: tempfile::TempDir,
}

impl Computer {
    fn new(url: &str) -> Computer {
        let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for folder in ["Mixes/Old", "Private"] {
            std::fs::create_dir_all(disk.path().join(folder)).unwrap();
        }
        std::fs::write(disk.path().join("Mixes/take.txt"), SONG).unwrap();
        std::fs::write(disk.path().join("Private/letter.txt"), b"private").unwrap();
        std::os::unix::fs::symlink(
            disk.path().join("Private"),
            disk.path().join("Mixes/way-out"),
        )
        .unwrap();
        let mut cfg = config(url, "attic", "Attic");
        cfg.stay_home = Some(Settings {
            roots: vec![disk.path().join("Mixes")],
        });
        cfg.save(dir.path()).unwrap();
        Computer { dir, disk }
    }

    fn at(&self, path: &str) -> PathBuf {
        std::fs::canonicalize(self.disk.path()).unwrap().join(path)
    }

    fn mount(&self, path: &str) -> String {
        self.at(path).to_string_lossy().into_owned()
    }

    async fn agent(&self) -> Arc<Agent> {
        Arc::new(open(self.dir.path()).await.unwrap())
    }
}

fn args(line: &str) -> Vec<String> {
    line.split_whitespace().map(str::to_string).collect()
}

fn list(root: &str, path: &str) -> Browse {
    Browse::List {
        root: root.into(),
        path: path.into(),
        offset: 0,
        limit: 50,
        hidden: true,
    }
}

#[test]
fn only_the_commands_named_here_run() {
    assert_eq!(command_of(&args("serve --stay-home")), Command::Serve);
    assert_eq!(
        command_of(&args("location add Mixes /m")),
        Command::AddLocation
    );
    for line in [
        "join --node n",
        "location rm Mixes",
        "location pause Mixes",
        "locations",
    ] {
        assert_eq!(command_of(&args(line)), Command::AfterAsking, "{line}");
    }
    for line in ["sign-in", "status", "help", ""] {
        assert_eq!(command_of(&args(line)), Command::Ordinary, "{line}");
    }
    // What gives files away or writes them, and whatever comes one day.
    for line in [
        "mount /m",
        "put a.wav",
        "backup Mixes NAS",
        "storage add fs NAS /n",
        "storage public NAS url",
        "own --all",
        "adopt /m --as Mixes",
        "place",
        "available",
        "pin a",
        "role storage-server",
        "rules run tidy --live",
        "share /m",
        "site build s",
        "kache group auto",
        "open drive:a",
        "warm drive:a",
        "mcp",
        "index",
        "sidecars",
        "status drive:a",
        "location",
        "location something-new",
        "something-new",
    ] {
        assert_eq!(command_of(&args(line)), Command::Refused, "{line}");
    }
}

#[test]
fn the_list_of_folders_is_full_paths() {
    let roots = |v: &str| roots_from(Some(OsString::from(v)));
    assert_eq!(roots_from(None), Ok(None));
    assert_eq!(roots(""), Ok(None));
    assert_eq!(
        roots("/a:/b c"),
        Ok(Some(vec![PathBuf::from("/a"), PathBuf::from("/b c")]))
    );
    assert!(roots("/a:b").is_err());
}

#[test]
fn a_config_keeps_that_its_files_stay() {
    let c = config("http://127.0.0.1:1", "attic", "Attic");
    let said = serde_json::to_string(&c).unwrap();
    assert!(
        !said.contains("stay_home"),
        "nothing new in an ordinary one"
    );
    let dir = tempfile::tempdir().unwrap();
    c.save(dir.path()).unwrap();
    assert!(!is_home(dir.path(), &args("serve")));
    assert!(is_home(dir.path(), &args("serve --stay-home")));
    add_root(dir.path(), Path::new("/m")).unwrap();
    add_root(dir.path(), Path::new("/m")).unwrap();
    let c = Config::load(dir.path()).unwrap();
    assert_eq!(c.stay_home.unwrap().roots, [PathBuf::from("/m")]);
    // Without the flag too, from then on.
    assert!(is_home(dir.path(), &args("serve")));
    // And when it joins again without it.
    config("http://127.0.0.1:1", "attic", "Attic")
        .save(dir.path())
        .unwrap();
    assert!(is_home(dir.path(), &args("serve")));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_location_is_marked_and_its_files_never_leave() {
    let (url, _data) = node().await;
    let c = Computer::new(&url);
    let a = c.agent().await;
    let l = a.add_location("Mixes", &c.at("Mixes")).unwrap();
    assert!(space::stays_home(&a.space, &l.id));
    let found = a.index_location(&l).await.unwrap();
    assert_eq!(found.files, 1);
    wait_until("the index is published", || {
        a.my_locations().iter().any(|x| !x.index.is_empty())
    })
    .await;

    // Everything that sends bytes refuses.
    let song = c.at("Mixes/take.txt");
    assert_eq!(a.answer_fetch(&l.id, "take.txt").await.unwrap_err(), STAYS);
    assert_eq!(a.keep_here(&song).await.unwrap_err(), STAYS);
    assert!(a.upload(None, &song).await.is_err());
    assert!(a.put(&song, None, "take.txt").await.is_err());
    assert_eq!(a.make_available().await, 0);
    let hash = drive_files::hash::of_bytes(SONG);
    let there = reqwest::get(format!("{url}/blobs/{hash}")).await.unwrap();
    assert_eq!(there.status(), reqwest::StatusCode::NOT_FOUND);
    // The big picture is as good as the photo.
    let big = ["thumb-1024".to_string()];
    let made = a.browse_sidecars(song, &big).await.unwrap_err();
    assert!(made.starts_with("no generator"), "{made}");
}

#[tokio::test(flavor = "multi_thread")]
async fn only_its_own_folders_are_shown() {
    let (url, _data) = node().await;
    let c = Computer::new(&url);
    let a = c.agent().await;
    let mixes = c.mount("Mixes");
    let l = a.add_location("Mixes", &c.at("Mixes")).unwrap();

    let Browsed::Roots(roots) = a.answer_browse(Browse::Roots).await.unwrap() else {
        panic!("roots");
    };
    let mounts: Vec<&str> = roots.iter().map(|r| r.mount.as_str()).collect();
    assert_eq!(
        mounts,
        [mixes.as_str()],
        "not the disk, not the home folder"
    );
    let Browsed::Listing(got) = a.answer_browse(list(&mixes, "")).await.unwrap() else {
        panic!("a listing");
    };
    let names: Vec<&str> = got.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        ["Old", "take.txt"],
        "nothing of a link that leads out"
    );
    for (root, path) in [
        ("/", ""),
        (mixes.as_str(), "../Private"),
        (mixes.as_str(), "way-out"),
        (c.mount("Private").as_str(), ""),
    ] {
        assert!(
            a.answer_browse(list(root, path)).await.is_err(),
            "{root} {path}"
        );
    }

    // A folder in one of them can be made a location from a browser; no
    // other, whatever another device writes in the registry.
    let index = |root: &str, path: &str| Browse::Index {
        root: root.into(),
        path: path.into(),
        name: "New".into(),
    };
    let Browsed::Key(old) = a.answer_browse(index(&mixes, "Old")).await.unwrap() else {
        panic!("its id");
    };
    assert!(space::stays_home(&a.space, &old));
    assert!(a.answer_browse(index("/", "etc")).await.is_err());
    assert!(a.add_location("Private", &c.at("Private")).is_err());
    let forged = Location {
        id: "forged".into(),
        name: "All".into(),
        path: "/".into(),
        ..l.clone()
    };
    space::add_location(&a.space, &forged).unwrap();
    a.commit_space();
    assert!(a.my_locations().iter().all(|x| x.id != "forged"));
    assert!(
        a.provide_location("forged", "etc/hosts", false)
            .await
            .is_err()
    );
    let keep = Browse::Keep {
        root: mixes,
        path: "Old".into(),
        at: "Old".into(),
    };
    assert_eq!(a.answer_browse(keep).await.unwrap_err(), STAYS);
}

/// A node from before says nothing of files that stay home.
async fn old_node() -> String {
    let app = axum::Router::new().route(
        "/status",
        axum::routing::get(|| async {
            axum::Json(serde_json::json!({ "version": "26.12.20", "capabilities": ["browse"] }))
        }),
    );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_does_not_know_is_not_connected_to_and_nothing_is_answered() {
    let old = old_node().await;
    let c = Computer::new(&old);
    let why = open(c.dir.path()).await.err().unwrap();
    assert!(why.contains("newer Drive"), "{why}");

    // One that went back to an older version between two connections.
    let (url, _data) = node().await;
    let c = Computer::new(&url);
    let a = c.agent().await;
    let l = a.add_location("Mixes", &c.at("Mixes")).unwrap();
    let home = a.home.clone().unwrap();
    assert!(home.trusted());
    home.doubt();
    assert!(a.answer_browse(Browse::Roots).await.is_err());
    a.cfg.lock().unwrap().node = format!("{}/sync", old.replace("http", "ws"));
    assert!(a.check_node().await.is_err());
    assert!(!home.trusted());
    assert!(a.index_location(&l).await.is_err(), "its index stays too");
    a.cfg.lock().unwrap().node = format!("{}/sync", url.replace("http", "ws"));
    a.check_node().await.unwrap();
    assert!(a.answer_browse(Browse::Roots).await.is_ok());
}

#[test]
fn an_answer_about_an_earlier_connection_is_worth_nothing() {
    let home = Home::with(Path::new("/nowhere"), Some(Vec::new()));
    let first = home.doubt();
    let second = home.doubt();
    assert!(!home.trust(first, "n1".into()) && !home.trusted());
    assert!(home.trust(second, "n1".into()) && home.is_node("n1"));
    assert!(!home.is_node("n2"));
    home.doubt();
    assert!(!home.is_node("n1"));
    // A node without an endpoint has none to be mistaken for.
    let third = home.connection();
    assert!(home.trust(third, String::new()) && !home.is_node(""));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ordinary_drives_folder_does_not_become_one() {
    let (url, _data) = node().await;
    let c = Computer::new(&url);
    let mut cfg = config(&url, "attic", "Attic");
    let dir = tempfile::tempdir().unwrap();
    cfg.save(dir.path()).unwrap();
    let a = Agent::start(dir.path(), cfg.clone()).await;
    a.registry(REGISTRY).await.unwrap();
    a.add_location("Mixes", &c.at("Mixes")).unwrap();
    crate::settle(&a).await.unwrap();
    drop(a);
    let why = open(dir.path()).await.err().unwrap();
    assert!(why.contains("--dir"), "{why}");
    assert!(Config::load(dir.path()).unwrap().stay_home.is_none());
    cfg.pins = vec!["1@2".into()];
    assert!(is_ordinary(&cfg));
}

/// Whether `from` may stay at the files' door of `to`.
async fn let_in(from: &Provider, to: &Provider) -> bool {
    let conn = from
        .endpoint()
        .connect(to.addr(), b"/iroh-bytes/4")
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), conn.closed())
        .await
        .is_err()
}

#[tokio::test(flavor = "multi_thread")]
async fn files_are_streamed_to_the_node_and_to_no_other_device() {
    let (url, _data) = node().await;
    let c = Computer::new(&url);
    let a = c.agent().await;
    let l = a.add_location("Mixes", &c.at("Mixes")).unwrap();
    let local = drive_transfer::Settings {
        relay: None,
        local_only: true,
    };
    a.start_transfer_with(local.clone(), Vec::new())
        .await
        .unwrap();
    let ask = Browse::ProvideLocation {
        location: l.id,
        path: "take.txt".into(),
    };
    let Browsed::StreamOnly(got) = a.answer_browse(ask).await.unwrap() else {
        panic!("an older node must not read this as a file to keep");
    };
    assert_eq!(got.hash, drive_files::hash::of_bytes(SONG));

    // Two endpoints the registry knows; one is the node's.
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let allow: drive_transfer::Allow = Arc::new(|_| true);
    let mut peers = Vec::new();
    for (name, dir) in ["hub", "laptop"].iter().zip(&dirs) {
        let p = Provider::start(dir.path(), &local, allow.clone())
            .await
            .unwrap();
        space::set_endpoint(&a.space, name, &p.id().to_string(), "").unwrap();
        peers.push(p);
    }
    a.commit_space();
    let home = a.home.clone().unwrap();
    assert!(home.trust(home.connection(), peers[0].id().to_string()));
    let to = a.provider.get().unwrap();
    assert!(let_in(&peers[0], to).await, "the node");
    assert!(!let_in(&peers[1], to).await, "another of the devices");
    home.doubt();
    assert!(!let_in(&peers[0], to).await, "the node, until it is asked");
}

#[test]
fn it_says_what_it_is() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let (url, _data) = node().await;
        let a = Computer::new(&url).agent().await;
        let caps = a.capabilities();
        assert!(caps.contains(&cap::STAY_HOME) && caps.contains(&cap::STAY_HOME_ONLY));
        assert!(!caps.contains(&cap::KEEP));
    });
}

#[test]
fn a_folder_an_ordinary_drive_shares_too_is_told_of() {
    let at = |id: &str, path: &str| Location {
        id: id.into(),
        name: id.into(),
        device: "studio".into(),
        path: path.into(),
        volume: String::new(),
        storage: String::new(),
        mirror_of: String::new(),
        index: String::new(),
        files: 0,
        bytes: 0,
        built: 0,
    };
    let mut bucket = at("bucket", "/mnt/audio");
    bucket.storage = "s3".into();
    let all = [
        at("audio", "/mnt/audio"),
        at("mixes", "/mnt/audio/Mixes"),
        at("same", "/mnt/audio/Mixes"),
        at("old", "/mnt/audio/Mixes/Old"),
        at("beside", "/mnt/audio/Mixes 2"),
        bucket,
    ];
    let said = overlapping(&all, &all[1]);
    assert_eq!(
        said,
        [
            "audio (/mnt/audio)",
            "same (/mnt/audio/Mixes)",
            "old (/mnt/audio/Mixes/Old)"
        ]
    );
}
