//! `Drive::held_by_node`: whether the node says it holds everything this
//! device has of a document, from the node's own answer to a join, without
//! downloading the document.

use std::time::Duration;

use drive_native::Drive;
use drive_proto::{ToClient, ToNode};
use futures_util::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;

const ID: &str = "home/drive:space";

async fn node() -> (String, tempfile::TempDir) {
    let data = tempfile::tempdir().unwrap();
    let opts = drive_node::Options {
        no_backfill: true,
        no_iroh: true,
        ..Default::default()
    };
    let app = drive_node::router(data.path(), Vec::new(), opts).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            l,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    (format!("ws://{addr}/sync"), data)
}

/// A node that welcomes, answers every join with "I have nothing", and
/// keeps no update it is sent (one that refuses what a device writes).
async fn forgetful_node() -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = l.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                    return;
                };
                while let Some(Ok(Message::Binary(b))) = ws.next().await {
                    let Ok(msg) = drive_proto::decode::<ToNode>(&b) else {
                        continue;
                    };
                    let answer = match msg {
                        ToNode::Hello { .. } => ToClient::Welcome { peer: 1 },
                        ToNode::Join { doc, .. } => ToClient::Synced {
                            doc,
                            bytes: Vec::new(),
                            version_vector: loro::VersionVector::default().encode(),
                        },
                        _ => continue,
                    };
                    let _ = ws
                        .send(Message::Binary(drive_proto::encode(&answer).into()))
                        .await;
                }
            });
        }
    });
    format!("ws://{addr}/sync")
}

async fn edit(url: &str) -> (Drive, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let d = Drive::connect(url, "t", dir.path()).await;
    let doc = d.open(ID).await;
    d.synced(ID).await;
    doc.get_map("devices").insert("a", "b").unwrap();
    d.commit(ID);
    (d, dir)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_took_the_change_says_so() {
    let (url, _data) = node().await;
    let (d, _dir) = edit(&url).await;
    assert!(d.held_by_node(ID, Duration::from_secs(5)).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_keeps_nothing_is_not_said_to_hold_it() {
    let url = forgetful_node().await;
    let (d, _dir) = edit(&url).await;
    assert!(!d.held_by_node(ID, Duration::from_millis(600)).await);
}
