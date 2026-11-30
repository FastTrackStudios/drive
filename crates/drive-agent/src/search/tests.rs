//! A Drive's own search against a server's (drive#215, phase 4): the same
//! hits for the same asks over a space of two locations on two devices;
//! answered offline; a device that keeps no catalog asks its peer and
//! downloads no index; the server in Drive's process answering `/search`
//! from the Drive's catalog.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use drive_files::index::{IndexEntry, LocationIndex};
use drive_files::search::Ask;
use drive_files::space::{self, Location};
use serde_json::{Value, json};

use super::*;
use crate::agent::{Agent, Config};

/// When both indexes were built.
const BUILT: i64 = 1_700_000_000_000;

async fn serve(app: axum::Router) -> String {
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
    format!("http://{addr}")
}

async fn node(
    search: Option<Arc<dyn drive_node::catalog::SearchSource>>,
) -> (String, tempfile::TempDir) {
    let data = tempfile::tempdir().unwrap();
    let opts = drive_node::Options {
        no_backfill: true,
        no_iroh: true,
        search,
        ..Default::default()
    };
    let app = drive_node::router(data.path(), Vec::new(), opts).await;
    (serve(app).await, data)
}

fn config(url: &str, catalog: Catalog) -> Config {
    let mut cfg = crate::adopt::tests::config(url, "pc1", "Studio PC");
    cfg.search = SearchConfig { catalog };
    cfg
}

async fn agent(dir: &std::path::Path, cfg: Config) -> Agent {
    cfg.save(dir).unwrap();
    Agent::start_with(dir, cfg.clone(), &cfg.device_name, dir.join("state")).await
}

fn file(path: &str, size: u64, mtime: i64, sampled: &str) -> IndexEntry {
    IndexEntry {
        path: path.into(),
        dir: false,
        size,
        mtime,
        sampled: sampled.into(),
    }
}

fn folder(path: &str, mtime: i64) -> IndexEntry {
    IndexEntry {
        path: path.into(),
        dir: true,
        size: 0,
        mtime,
        sampled: String::new(),
    }
}

/// Two locations on two devices; one content on both, every mtime its own
/// (so the order is the same however ties would fall).
fn indexes() -> [LocationIndex; 2] {
    let at = |location: &str, entries| LocationIndex {
        location: location.into(),
        root: format!("/{location}"),
        built: BUILT,
        entries,
    };
    [
        at(
            "studio",
            vec![
                folder("Drums", 10),
                file("Drums/Kick 01.wav", 100, 11, "aa01"),
                file("Drums/Kick 02.WAV", 200, 12, "aa02"),
                file("Drums/snare.aif", 300, 13, "aa03"),
                file("Drums/kick notes.txt", 5, 14, ""),
                file("Mixes/final mix.wav", 900, 15, "bb01"),
                file("Mixes/tar.gz.bak", 1, 16, "cc01"),
            ],
        ),
        at(
            "laptop",
            vec![
                folder("Backup", 20),
                folder("Backup/Kicks", 21),
                file("Backup/Kicks/Kick 01.wav", 100, 22, "aa01"),
                file("Backup/final mix copy.wav", 900, 23, "bb01"),
                file("Backup/.wav", 7, 24, "dd01"),
                file("Backup/song.mp3", 400, 25, "ee01"),
            ],
        ),
    ]
}

fn location(id: &str, device: &str, name: &str) -> Location {
    Location {
        id: id.into(),
        name: name.into(),
        device: device.into(),
        path: format!("/{id}"),
        volume: "/".into(),
        storage: String::new(),
        mirror_of: String::new(),
        // No published index: nothing is downloaded behind the test.
        index: String::new(),
        files: 0,
        bytes: 0,
        built: BUILT,
    }
}

/// The registry: two devices, a location on each.
fn register(a: &Agent) {
    for (id, name) in [("pc1", "Studio PC"), ("pc2", "Laptop")] {
        space::add_device(&a.space, &crate::agent::this_device(id, name)).unwrap();
    }
    space::add_location(&a.space, &location("studio", "pc1", "Studio")).unwrap();
    space::add_location(&a.space, &location("laptop", "pc2", "Laptop")).unwrap();
    a.commit_space();
}

fn asks() -> Vec<Ask> {
    let ask = |q: &str, exts: &[&str], sampled: &[&str], limit: Option<i64>| Ask {
        q: q.into(),
        exts: exts.iter().map(|s| s.to_string()).collect(),
        sampled: sampled.iter().map(|s| s.to_string()).collect(),
        limit,
    };
    vec![
        ask("kick", &[], &[], None),
        ask("KICK 01", &[], &[], None),
        ask("kick", &["wav"], &[], None),
        ask("", &["wav"], &[], None),
        ask("", &["WAV", ".aif", "gz"], &[], None),
        ask("", &[], &["aa01", "bb01"], None),
        ask("mix", &[], &["bb01"], None),
        ask("backup", &[], &[], None),
        ask("a", &[], &[], Some(3)),
        ask("nothing like it", &[], &[], None),
        ask("", &[], &[], None),
    ]
}

/// The hits of an answer without when each index was built: a server
/// says when the registry recorded its location's index (its
/// publication), a Drive when the copy it searched was built.
fn same(v: &Value) -> Vec<Value> {
    hits(v)
        .into_iter()
        .map(|mut h| {
            h.as_object_mut().unwrap().remove("index_built");
            h
        })
        .collect()
}

/// The hits of an answer, without who is online (a server knows who is
/// connected to it, a Drive who is in the registry's presence).
fn hits(v: &Value) -> Vec<Value> {
    v["results"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|mut h| {
            h.as_object_mut().unwrap().remove("online");
            h
        })
        .collect()
}

async fn node_search(url: &str, ask: &Ask) -> Value {
    reqwest::Client::new()
        .post(format!("{url}/search"))
        .query(&[("space", "home")])
        .json(&json!({
            "q": ask.q, "exts": ask.exts, "sampled": ask.sampled,
            "limit": ask.limit.unwrap_or(100),
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

#[tokio::test]
async fn a_drive_finds_what_the_server_finds() {
    let (url, _node) = node(None).await;
    let dir = tempfile::tempdir().unwrap();
    let a = agent(dir.path(), config(&url, Catalog::Full)).await;
    tokio::time::timeout(Duration::from_secs(20), a.drive.online())
        .await
        .expect("online");
    register(&a);
    // Both indexes published: the registry says when.
    for id in ["studio", "laptop"] {
        space::set_index(&a.space, id, &"ab".repeat(32), 6, 1000).unwrap();
    }
    a.commit_space();
    let http = reqwest::Client::new();
    for index in indexes() {
        let r = http
            .put(format!("{url}/index/home/{}", index.location))
            .body(drive_files::index::encode(&index))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        a.index_db.db().await.unwrap().put(&index).await.unwrap();
    }
    // The server names hits once the registry has reached it.
    let probe = Ask {
        q: "kick".into(),
        ..Ask::default()
    };
    for _ in 0..100 {
        let v = node_search(&url, &probe).await;
        if hits(&v).iter().any(|h| h["location_name"] == "Laptop") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for ask in asks() {
        let server = node_search(&url, &ask).await;
        let here = answer_here(&a, &ask).await.unwrap().expect("a catalog");
        assert_eq!(server["source"], "server");
        assert_eq!(here["source"], "local");
        assert_eq!(same(&here), same(&server), "{ask:?}");
        // Each says how fresh every location's index is.
        for h in hits(&server) {
            assert!(h["index_built"].as_i64().unwrap() > BUILT, "{h}");
        }
        for h in hits(&here) {
            assert_eq!(h["index_built"], BUILT, "{h}");
        }
    }
    // What the hits say, read once: names, copies, freshness.
    let v = answer_here(&a, &asks()[1]).await.unwrap().unwrap();
    let h = hits(&v);
    assert_eq!(h.len(), 2);
    let studio = h.iter().find(|h| h["location"] == "studio").unwrap();
    assert_eq!(studio["device_name"], "Studio PC");
    assert_eq!(studio["copies"], 2);
    assert_eq!(studio["index_built"], BUILT);
    // This device is the one known to be on.
    let on: Vec<bool> = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["online"].as_bool().unwrap())
        .collect();
    assert_eq!(on.iter().filter(|o| **o).count(), 1);
}

#[tokio::test]
async fn a_drive_searches_with_no_server_reachable() {
    // Nothing listens there.
    let dir = tempfile::tempdir().unwrap();
    let a = agent(dir.path(), config("http://127.0.0.1:9", Catalog::Full)).await;
    register(&a);
    for index in indexes() {
        a.index_db.db().await.unwrap().put(&index).await.unwrap();
    }
    let ask = Ask {
        q: "kick".into(),
        exts: vec!["wav".into()],
        ..Ask::default()
    };
    let v = answer(&a, &ask).await.unwrap();
    assert_eq!(v["source"], "local");
    let mut found: Vec<String> = hits(&v)
        .iter()
        .map(|h| {
            format!(
                "{}:{}",
                h["location_name"].as_str().unwrap(),
                h["path"].as_str().unwrap()
            )
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        [
            "Laptop:Backup/Kicks/Kick 01.wav",
            "Studio:Drums/Kick 01.wav",
            "Studio:Drums/Kick 02.WAV",
        ]
    );
    // A Drive with nothing downloaded yet and no peer: an empty answer.
    let empty_dir = tempfile::tempdir().unwrap();
    let b = agent(
        empty_dir.path(),
        config("http://127.0.0.1:9", Catalog::Full),
    )
    .await;
    let v = answer(&b, &ask).await.unwrap();
    assert_eq!(v["results"], json!([]));
}

#[tokio::test]
async fn a_peer_device_asks_its_peer_and_downloads_no_index() {
    let asked: Arc<Mutex<Vec<Value>>> = Arc::default();
    let seen = asked.clone();
    let peer = axum::Router::new().route(
        "/search",
        axum::routing::post(
            move |axum::extract::Query(q): axum::extract::Query<
                std::collections::HashMap<String, String>,
            >,
                  axum::Json(body): axum::Json<Value>| {
                let seen = seen.clone();
                async move {
                    seen.lock()
                        .unwrap()
                        .push(json!({ "space": q["space"], "body": body }));
                    axum::Json(json!({ "results": [{ "path": "x.wav" }], "source": "server" }))
                }
            },
        ),
    );
    let url = serve(peer).await;
    let dir = tempfile::tempdir().unwrap();
    let a = agent(dir.path(), config(&url, Catalog::Peer)).await;
    // Another device's location, its index published: a full catalog
    // would download it.
    space::add_device(&a.space, &crate::agent::this_device("pc2", "Laptop")).unwrap();
    let mut l = location("laptop", "pc2", "Laptop");
    l.index = "ab".repeat(32);
    space::add_location(&a.space, &l).unwrap();
    a.commit_space();
    a.sync_indexes().await;
    assert_eq!(a.index_db.meta("laptop").await.unwrap(), None);
    assert!(
        a.index_db
            .db()
            .await
            .unwrap()
            .built()
            .await
            .unwrap()
            .is_empty()
    );

    let ask = Ask {
        q: "kick".into(),
        sampled: vec!["aa01".into()],
        ..Ask::default()
    };
    let v = answer(&a, &ask).await.unwrap();
    assert_eq!(v["source"], "server");
    assert_eq!(v["results"][0]["path"], "x.wav");
    let asked = asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["space"], "home");
    assert_eq!(asked[0]["body"]["q"], "kick");
    assert_eq!(asked[0]["body"]["sampled"], json!(["aa01"]));
    // A command (no agent started) asks the peer too.
    let v = answer_in(dir.path(), &config(&url, Catalog::Peer), &ask)
        .await
        .unwrap();
    assert_eq!(v["source"], "server");
}

#[tokio::test]
async fn the_server_in_drives_process_answers_from_the_drives_catalog() {
    let source = Arc::new(ServerSearch::default());
    let (url, _node) = node(Some(
        source.clone() as Arc<dyn drive_node::catalog::SearchSource>
    ))
    .await;
    let ask = || {
        reqwest::Client::new()
            .get(format!("{url}/search"))
            .query(&[("space", "home"), ("q", "kick"), ("exts", "wav")])
            .send()
    };
    // Before the agent is there: no answer yet.
    assert!(!ask().await.unwrap().status().is_success());
    let dir = tempfile::tempdir().unwrap();
    // Its device's node is elsewhere (unreachable): the Drive's own data.
    let a = Arc::new(agent(dir.path(), config("http://127.0.0.1:9", Catalog::Full)).await);
    register(&a);
    for index in indexes() {
        a.index_db.db().await.unwrap().put(&index).await.unwrap();
    }
    source.attach(a.clone());
    let v: Value = ask().await.unwrap().json().await.unwrap();
    assert_eq!(v["source"], "local");
    assert_eq!(hits(&v).len(), 3);
    // Another space's search is not this Drive's to answer.
    let other = reqwest::Client::new()
        .get(format!("{url}/search"))
        .query(&[("space", "other"), ("q", "kick")])
        .send()
        .await
        .unwrap();
    assert!(!other.status().is_success());
}

#[test]
fn the_catalog_setting_reads_from_config_and_flags() {
    let cfg: SearchConfig = serde_json::from_value(json!({ "catalog": "peer" })).unwrap();
    assert!(!cfg.full());
    assert!(SearchConfig::default().full());
    let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        asked_catalog(&args(&["serve", "--search-catalog", "peer"])).unwrap(),
        Some(Catalog::Peer)
    );
    assert_eq!(asked_catalog(&args(&["serve"])).unwrap(), None);
    assert!(asked_catalog(&args(&["serve", "--search-catalog", "some"])).is_err());
}
