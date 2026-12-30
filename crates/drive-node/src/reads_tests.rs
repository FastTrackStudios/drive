//! How a file read by its content address is answered.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use drive_files::tree;
use tower::ServiceExt;

use crate::auth::Principal;

const ORG: &str = "band";

struct Said(StatusCode, HeaderMap, Bytes);

async fn ask(app: &Router, method: Method, url: &str, headers: &[(&str, &str)]) -> Said {
    let mut req = Request::builder().method(method).uri(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = res.into_parts();
    let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
    Said(parts.status, parts.headers, body)
}

/// A node with an issuer: `sam` is of the org, `kim` of another.
async fn node(dir: &std::path::Path) -> (Router, std::sync::Arc<crate::rooms::Rooms>) {
    node_with(dir, false).await
}

async fn node_with(
    dir: &std::path::Path,
    signed_reads: bool,
) -> (Router, std::sync::Arc<crate::rooms::Rooms>) {
    let opts = crate::Options {
        issuer: Some("http://127.0.0.1:9".into()),
        no_iroh: true,
        no_backfill: true,
        signed_reads,
        api_at: vec!["/studio/api".into()],
        ..Default::default()
    };
    let (app, rooms) = crate::build(dir, Vec::new(), opts).await;
    for (token, org) in [("sam", ORG), ("kim", "elsewhere")] {
        let p = Principal {
            who: token.into(),
            orgs: vec![org.into()],
            all: false,
        };
        rooms.auth.remember(token, p).await;
    }
    (app, rooms)
}

/// A file of the org's tree; its hash.
async fn file(app: &Router, rooms: &crate::rooms::Rooms, name: &str) -> String {
    let bytes = format!("the bytes of {name}");
    let hash = drive_files::hash::of_bytes(bytes.as_bytes());
    let req = Request::put(format!("/blobs/{hash}"))
        .header("authorization", "Bearer sam")
        .body(Body::from(bytes.clone()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert!(res.status().is_success(), "{}", res.status());
    rooms
        .edit(&drive_files::files_doc(ORG), "t", |d| {
            let f = tree::create_file(d, None, name).unwrap();
            tree::set_content(d, f, bytes.len() as u64, &hash).unwrap();
        })
        .await
        .unwrap();
    rooms.flush_now().await;
    hash
}

#[tokio::test]
async fn an_address_is_kept_by_the_browser_that_asked_and_asked_again() {
    let dir = tempfile::tempdir().unwrap();
    let (app, rooms) = node(dir.path()).await;
    let hash = file(&app, &rooms, "a.txt").await;
    let url = format!("/blobs/{hash}");
    let whole = ask(&app, Method::GET, &url, &[]).await;
    assert_eq!(whole.1[header::CACHE_CONTROL], "private, no-cache");
    let part = ask(&app, Method::GET, &url, &[("range", "bytes=0-2")]).await;
    assert_eq!(part.1[header::CACHE_CONTROL], "private, no-cache");
    let tag = whole.1[header::ETAG].to_str().unwrap().to_string();
    let again = ask(&app, Method::GET, &url, &[("if-none-match", &tag)]).await;
    assert_eq!(again.0, StatusCode::NOT_MODIFIED);
    assert!(again.2.is_empty());
    assert_eq!(again.1[header::ETAG], tag);
    let other = ask(&app, Method::GET, &url, &[("if-none-match", "\"x\"")]).await;
    assert_eq!((other.0, other.2), (StatusCode::OK, whole.2));
}

#[tokio::test]
async fn who_put_a_blob_is_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let (app, rooms) = node(dir.path()).await;
    let hash = file(&app, &rooms, "a.txt").await;
    assert_eq!(rooms.store.blob_put_by(&hash).await.unwrap(), [ORG]);
}

#[tokio::test]
async fn reads_without_a_sign_in_are_counted_by_app_and_day() {
    let dir = tempfile::tempdir().unwrap();
    let (app, rooms) = node(dir.path()).await;
    let plain = file(&app, &rooms, "plain.txt").await;
    rooms.auth.refuse("old").await;
    let url = format!("/blobs/{plain}");
    let agent = ("user-agent", "drive-agent/26.12.18");
    for headers in [
        vec![agent],
        vec![agent],
        vec![("authorization", "Bearer old"), agent],
        // Nobody could be asked about it: said by itself.
        vec![("authorization", "Bearer who"), agent],
        // Signed in, or nothing there: not counted.
        vec![("authorization", "Bearer sam"), agent],
    ] {
        ask(&app, Method::GET, &url, &headers).await;
    }
    ask(
        &app,
        Method::GET,
        &format!("/blobs/{}", "0".repeat(64)),
        &[agent],
    )
    .await;
    // Counted after the answer.
    rooms.open_reads.settled().await;
    rooms.open_reads.write().await;
    let kept = rooms.store.open_reads(10).await.unwrap();
    let said: Vec<_> = kept
        .iter()
        .map(|c| {
            (
                c.kind.route.as_str(),
                c.kind.app.as_str(),
                c.kind.stale,
                c.reads,
            )
        })
        .collect();
    assert_eq!(
        said,
        [
            ("blobs", "drive-agent/26.12.18", false, 2),
            ("blobs", "drive-agent/26.12.18", true, 1),
            ("blobs", "not looked into", false, 1),
        ]
    );
    let status = ask(
        &app,
        Method::GET,
        "/status?space=band",
        &[("authorization", "Bearer sam")],
    )
    .await;
    let body = String::from_utf8_lossy(&status.2).into_owned();
    assert!(
        body.contains("\"open_reads\":[{") && !body.contains(&plain),
        "{body}"
    );
}

#[tokio::test]
async fn with_the_switch_on_an_address_is_read_signed_in_only() {
    let dir = tempfile::tempdir().unwrap();
    let (app, rooms) = node_with(dir.path(), true).await;
    let hash = file(&app, &rooms, "a.txt").await;
    let (first, rest) = hash.split_at(1);
    let spelled = format!("%{:02x}{rest}", first.as_bytes()[0]);
    for url in [
        format!("/blobs/{hash}"),
        format!("/blobs/{hash}?name=a.txt&inline=1"),
        format!("/blobs/{spelled}"),
        format!("/studio/api/blobs/{hash}"),
        format!("/sidecar/{hash}/thumb-256?make=0"),
        format!("/sidecar/{}/peaks", hash.to_uppercase()),
        // The same for a file that is not here: nothing is said of it.
        format!("/blobs/{}", "0".repeat(64)),
    ] {
        for method in [Method::GET, Method::HEAD] {
            for headers in [vec![], vec![("range", "bytes=0-3")]] {
                let Said(status, h, body) = ask(&app, method.clone(), &url, &headers).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {url}");
                assert_eq!(h[header::CACHE_CONTROL], "no-store");
                assert!(!String::from_utf8_lossy(&body).contains("bytes of"));
            }
        }
    }
    let url = format!("/blobs/{hash}");
    // The issuer cannot be asked about this one: not a refusal.
    let unsure = ask(&app, Method::GET, &url, &[("authorization", "Bearer x")]).await;
    assert_eq!(unsure.0, StatusCode::SERVICE_UNAVAILABLE);
    // Somebody at the issuer, of no org or of one that has nothing here.
    let nobody = Principal {
        who: "nobody".into(),
        orgs: Vec::new(),
        all: false,
    };
    rooms.auth.remember("nobody", nobody).await;
    for token in ["Bearer nobody", "Bearer kim"] {
        let said = ask(&app, Method::GET, &url, &[("authorization", token)]).await;
        assert_eq!(said.0, StatusCode::FORBIDDEN, "{token}");
    }
    for who in [
        ("authorization", "Bearer sam"),
        ("cookie", "drive_token=sam"),
    ] {
        for method in [Method::GET, Method::HEAD] {
            assert_eq!(ask(&app, method, &url, &[who]).await.0, StatusCode::OK);
        }
        let some = ask(&app, Method::GET, &url, &[who, ("range", "bytes=0-2")]).await;
        assert_eq!(
            (some.0, &some.2[..]),
            (StatusCode::PARTIAL_CONTENT, &b"the"[..])
        );
    }
    rooms.open_reads.write().await;
    assert!(rooms.store.open_reads(10).await.unwrap().is_empty());
}

#[tokio::test]
async fn with_the_switch_off_a_read_waits_for_no_issuer() {
    let dir = tempfile::tempdir().unwrap();
    // It takes the connection and says nothing.
    let hangs = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let opts = crate::Options {
        issuer: Some(format!("http://{}", hangs.local_addr().unwrap())),
        no_iroh: true,
        no_backfill: true,
        ..Default::default()
    };
    let (app, rooms) = crate::build(dir.path(), Vec::new(), opts).await;
    let sam = Principal {
        who: "sam".into(),
        orgs: vec![ORG.into()],
        all: false,
    };
    rooms.auth.remember("sam", sam).await;
    let hash = file(&app, &rooms, "a.txt").await;
    let url = format!("/blobs/{hash}");
    let read = ask(&app, Method::GET, &url, &[("authorization", "Bearer who")]);
    let answer = tokio::time::timeout(std::time::Duration::from_secs(3), read).await;
    assert_eq!(answer.expect("at once").0, StatusCode::OK);
}

/// As [`ask`], from this computer itself: a loopback address, by a local
/// name.
async fn ask_beside(app: &Router, url: &str, token: &str) -> StatusCode {
    let mut req = Request::get(url)
        .header("host", "127.0.0.1:8096")
        .header("authorization", token)
        .body(Body::empty())
        .unwrap();
    let from: std::net::SocketAddr = "127.0.0.1:50000".parse().unwrap();
    req.extensions_mut()
        .insert(axum::extract::ConnectInfo(from));
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn a_computer_reads_from_its_own_node_with_any_token() {
    for signed_reads in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (app, rooms) = node_with(dir.path(), signed_reads).await;
        let hash = file(&app, &rooms, "a.txt").await;
        rooms.auth.refuse("old").await;
        for token in ["Bearer old", "Bearer nobody-can-say"] {
            let said = ask_beside(&app, &format!("/blobs/{hash}"), token).await;
            assert_eq!(said, StatusCode::OK, "{token}");
        }
        rooms.open_reads.settled().await;
        rooms.open_reads.write().await;
        assert!(rooms.store.open_reads(10).await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn only_so_many_reads_are_looked_into_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let (_app, rooms) = node(dir.path()).await;
    let turns: Vec<_> = std::iter::from_fn(|| rooms.open_reads.turn()).collect();
    assert!(!turns.is_empty() && rooms.open_reads.turn().is_none());
    drop(turns);
    assert!(rooms.open_reads.turn().is_some());
}
