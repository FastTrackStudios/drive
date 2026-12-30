//! The copies in a real browser's IndexedDB. Built for wasm, and run by
//! `wasm-bindgen-test-runner` in a page: nothing else here has a database.
#![cfg(target_arch = "wasm32")]

use drive_client::loro::{ExportMode, LoroDoc};
use drive_client::{Account, Drive, Owner, kept, sleep};
use wasm_bindgen_test::{wasm_bindgen_test, wasm_bindgen_test_configure};

wasm_bindgen_test_configure!(run_in_browser);

/// A server nobody answers for.
const URL: &str = "ws://127.0.0.1:9/sync";

fn owner(subject: &str) -> Owner {
    let account = Account::Known {
        issuer: "https://issuer.example".into(),
        subject: subject.into(),
    };
    Owner::new(URL, account)
}

/// A document with `key` in it, exported.
fn made(key: &str) -> Vec<u8> {
    let doc = LoroDoc::new();
    doc.get_map("m").insert(key, true).unwrap();
    doc.export(ExportMode::Snapshot).unwrap()
}

async fn entries(owner: &Owner, id: &str) -> usize {
    let doc = kept::read(Some(owner), id).await.unwrap();
    doc.map_or(0, |doc| doc.get_map("m").len())
}

#[wasm_bindgen_test]
async fn copies_are_added_read_and_listed_per_owner() {
    let (ana, ben) = (owner("page-ana"), owner("page-ben"));
    let id = "home/test:page";
    assert_eq!(kept::ids(Some(&ana)).await.unwrap(), Vec::<String>::new());
    kept::add(&ana, id, &made("a")).await.unwrap();
    kept::add(&ana, id, &made("b")).await.unwrap();
    assert_eq!(entries(&ana, id).await, 2);
    assert_eq!(kept::ids(Some(&ana)).await.unwrap(), [id]);
    assert_eq!(entries(&ben, id).await, 0);
    assert!(kept::owners().await.contains(&ana));
    assert!(kept::add(&ana, id, b"not a document").await.is_err());
    assert_eq!(entries(&ana, id).await, 2, "it is as it was");
}

#[wasm_bindgen_test]
async fn two_that_are_added_at_once_are_both_there() {
    let ana = owner("page-at-once");
    let id = "home/test:at-once";
    let (tell, told) = futures_channel::mpsc::unbounded();
    for i in 0..12 {
        let (ana, tell) = (ana.clone(), tell.clone());
        wasm_bindgen_futures::spawn_local(async move {
            let added = kept::add(&ana, id, &made(&format!("k{i}"))).await;
            tell.unbounded_send(added).unwrap();
        });
    }
    drop(tell);
    let mut told = told;
    for _ in 0..12 {
        told.recv().await.unwrap().unwrap();
    }
    assert_eq!(entries(&ana, id).await, 12);
}

#[wasm_bindgen_test]
async fn an_edit_made_before_the_copy_is_read_keeps_what_is_in_it() {
    let ana = owner("page-before-read");
    let id = "home/test:before-read";
    for round in 0..10 {
        let (drive, _events) = Drive::connect_for(Some(URL.into()), None, ana.clone());
        let doc = drive.open(id);
        doc.get_map("m").insert(&format!("k{round}"), true).unwrap();
        drive.commit(id);
        drive.retire();
    }
    for _ in 0..100 {
        if entries(&ana, id).await == 10 {
            break;
        }
        sleep(20).await;
    }
    assert_eq!(entries(&ana, id).await, 10);

    let (drive, _events) = Drive::connect_for(Some(URL.into()), None, ana);
    let doc = drive.open(id);
    while !drive.is_restored(id) {
        sleep(10).await;
    }
    assert_eq!(doc.get_map("m").len(), 10);
}
