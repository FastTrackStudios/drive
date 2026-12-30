//! Time Studio's Home search against a copy of a node's database, warm and
//! right after its space document changes (the names read again), and a
//! read of that document beside it:
//! `cargo run --release -p drive-node --example search_bench -- DB SPACE`.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Query, State};
use drive_node::catalog::{self, Catalog};
use drive_node::rooms::Rooms;

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (db, space) = (&args[1], args[2].clone());
    let store = drive_node::store::Store::open(std::path::Path::new(db))
        .await
        .unwrap();
    let rooms = Arc::new(Rooms::new(store, drive_node::auth::Auth::new(None)));
    let blobs_dir = tempfile::tempdir().unwrap();
    let c = Catalog {
        rooms: rooms.clone(),
        blobs: drive_files::storage::StorageConfig::Fs {
            root: blobs_dir.path().to_string_lossy().into_owned(),
        }
        .blobs()
        .unwrap(),
        names: Default::default(),
        reports: Default::default(),
    };
    let doc = drive_files::space_doc(&space);
    let t = Instant::now();
    rooms.read(&doc, |_| ()).await;
    println!("load the space document: {:?}", t.elapsed());
    let query: HashMap<String, String> = [
        ("space".to_string(), space.clone()),
        ("q".to_string(), String::new()),
        ("exts".to_string(), "setlist".to_string()),
        ("limit".to_string(), "200".to_string()),
    ]
    .into();
    let search = |label: &'static str| {
        let (c, query) = (c.clone(), query.clone());
        async move {
            let t = Instant::now();
            let r = catalog::search(State(c), Query(query)).await.unwrap();
            let n = r.0["results"].as_array().map_or(0, Vec::len);
            println!("{label}: {n} results in {:?}", t.elapsed());
        }
    };
    search("first search").await;
    search("warm search").await;
    for round in 0..3 {
        // Any change to the space document: the names are read again.
        rooms
            .edit(&doc, "bench", |d| {
                d.get_map("bench").insert("round", round as i64).unwrap();
            })
            .await
            .unwrap();
        let beside = {
            let rooms = rooms.clone();
            let doc = doc.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let t = Instant::now();
                rooms.read(&doc, |d| d.get_map("bench").len()).await;
                t.elapsed()
            })
        };
        search("search after a change").await;
        println!(
            "  a document read beside it waited {:?}",
            beside.await.unwrap()
        );
    }
}
