//! `/sync` opened the way a browser opens it: through the proxy, under an
//! app's `/studio/api`, from a page that holds a sign-in. A browser cannot
//! set an `Authorization` header on a WebSocket, so what it sends is the
//! page's cookies and, as its first message, `Hello` with the token.

use std::net::SocketAddr;

use drive_proto::{ToClient, ToNode};
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use crate::Options;
use crate::auth::local::tests::{Signer, issuer};

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// A node as the infra container runs it (an empty app at `/studio`, so
/// the routes are also under `/studio/api`), with an issuer whose tokens
/// are really signed.
struct Node {
    addr: SocketAddr,
    signer: Signer,
    issuer_url: String,
    claims: serde_json::Value,
    _dir: tempfile::TempDir,
}

async fn node() -> Node {
    let dir = tempfile::tempdir().unwrap();
    let issuer = issuer().await;
    let signer = Signer::new("k1");
    issuer.publish(&[&signer]);
    let opts = Options {
        issuer: Some(issuer.url.clone()),
        org: Some("church".into()),
        no_iroh: true,
        no_backfill: true,
        ..Options::default()
    };
    let app_dir = dir.path().join("app");
    std::fs::create_dir_all(&app_dir).unwrap();
    let (app, _rooms) =
        crate::build(dir.path(), vec![("/studio".to_string(), app_dir)], opts).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    Node {
        addr,
        signer,
        claims: issuer.claims(),
        issuer_url: issuer.url,
        _dir: dir,
    }
}

impl Node {
    /// The access token the issuer gives a page that signed in.
    fn token(&self) -> String {
        self.signer.sign(&self.claims)
    }
}

/// What a page on `https://session.example` sends to open the socket:
/// the proxy's `X-Forwarded-*`, the page's `Origin`, and its cookies.
async fn open(addr: SocketAddr, cookie: Option<String>) -> Socket {
    let mut req = format!("ws://{addr}/studio/api/sync")
        .into_client_request()
        .unwrap();
    let h = req.headers_mut();
    h.insert("origin", "https://session.example".parse().unwrap());
    h.insert("x-forwarded-for", "203.0.113.7".parse().unwrap());
    h.insert("x-forwarded-proto", "https".parse().unwrap());
    h.insert("x-forwarded-host", "session.example".parse().unwrap());
    if let Some(cookie) = cookie {
        h.insert("cookie", cookie.parse().unwrap());
    }
    tokio_tungstenite::connect_async(req).await.unwrap().0
}

async fn say(socket: &mut Socket, m: ToNode) {
    socket
        .send(Message::Binary(drive_proto::encode(&m).into()))
        .await
        .unwrap();
}

async fn heard(socket: &mut Socket) -> Option<ToClient> {
    loop {
        let next = tokio::time::timeout(std::time::Duration::from_secs(10), socket.next())
            .await
            .expect("the node answers");
        match next {
            Some(Ok(Message::Binary(bytes))) => return drive_proto::decode(&bytes).ok(),
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return None,
            Some(Ok(_)) => continue,
        }
    }
}

fn hello(token: Option<String>) -> ToNode {
    ToNode::Hello {
        version: drive_proto::HELLO,
        name: "a page".into(),
        token,
    }
}

#[tokio::test]
async fn a_signed_in_page_is_let_into_sync_with_its_token() {
    let n = node().await;
    let token = n.token();
    // The page's cookie as the web build sets it, and the token in `Hello`.
    let mut socket = open(n.addr, Some(format!("drive_token={token}"))).await;
    say(&mut socket, hello(Some(token))).await;
    assert!(
        matches!(heard(&mut socket).await, Some(ToClient::Welcome { .. })),
        "a signed-in page is welcomed"
    );
}

#[tokio::test]
async fn a_page_with_no_sign_in_is_refused_and_stays_refused() {
    let n = node().await;
    let mut socket = open(n.addr, None).await;
    say(&mut socket, hello(None)).await;
    assert!(
        matches!(heard(&mut socket).await, Some(ToClient::Error { message }) if message == "sign in")
    );
    assert!(heard(&mut socket).await.is_none(), "and hung up on");
    // Junk is no better than nothing.
    let mut socket = open(n.addr, None).await;
    say(&mut socket, hello(Some("not-a-token".into()))).await;
    assert!(
        matches!(heard(&mut socket).await, Some(ToClient::Error { message }) if message == "sign in")
    );
    let _ = &n.issuer_url;
}
