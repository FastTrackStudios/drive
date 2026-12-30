//! Requests of a signed-in app whose token ran out, or is refused: renewed
//! once, whoever asks, and asked once more.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::boot_tests::{DIR, on_its_own};
use crate::{auth, env};

/// A node and its issuer in one: `/oauth2/token` gives token after token, a
/// refresh token being good once, `/blobs/` takes the newest token alone,
/// and `/never` takes none.
#[derive(Default)]
struct Server {
    /// How long the issuer takes to say what it has already done, in ms.
    slow: AtomicU32,
    given: AtomicU32,
    misused: AtomicU32,
    refused: AtomicU32,
    good: Mutex<String>,
}

impl Server {
    fn answer(&self, request: &str) -> (u16, String) {
        let good = self.good.lock().unwrap().clone();
        let path = request.split(' ').nth(1).unwrap_or("");
        if path == "/oauth2/token" {
            let n = self.given.load(Ordering::SeqCst);
            if !request.contains(&format!("refresh_token=r{n}&")) {
                self.misused.fetch_add(1, Ordering::SeqCst);
                return (400, r#"{"error":"invalid_grant"}"#.into());
            }
            let n = n + 1;
            self.given.store(n, Ordering::SeqCst);
            *self.good.lock().unwrap() = format!("t{n}");
            let body = serde_json::json!({
                "access_token": format!("t{n}"),
                "refresh_token": format!("r{n}"),
                "expires_in": 3600,
            });
            return (200, body.to_string());
        }
        let token = request
            .lines()
            .find_map(|l| l.strip_prefix("authorization: Bearer "))
            .unwrap_or("");
        if path.starts_with("/blobs/") && token == good {
            return (200, "the file".into());
        }
        self.refused.fetch_add(1, Ordering::SeqCst);
        (401, String::new())
    }

    async fn serve(self: Arc<Self>) -> String {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = socket.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            loop {
                let (mut to, _) = socket.accept().await.unwrap();
                let server = self.clone();
                tokio::spawn(async move {
                    let mut asked = Vec::new();
                    let mut some = [0; 4096];
                    loop {
                        let n = to.read(&mut some).await.unwrap_or(0);
                        asked.extend_from_slice(&some[..n]);
                        let text = String::from_utf8_lossy(&asked).into_owned();
                        let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                            let long = head
                                .lines()
                                .find_map(|l| l.strip_prefix("content-length: "))
                                .map_or(0, |l| l.parse().unwrap());
                            body.len() >= long
                        });
                        if n > 0 && !whole {
                            continue;
                        }
                        let (status, body) = server.answer(&text);
                        if text.contains(" /oauth2/token ") {
                            let slow = server.slow.load(Ordering::SeqCst);
                            drive_client::sleep(slow).await;
                        }
                        let answer = format!(
                            "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = to.write_all(answer.as_bytes()).await;
                        return;
                    }
                });
            }
        });
        at
    }
}

/// Keep the sign-in the server gave last, as running out in `left` ms.
fn keep(at: &str, n: u32, left: f64) {
    let tokens = serde_json::json!({
        "issuer": format!("http://{at}"),
        "client_id": "drive",
        "access_token": format!("t{n}"),
        "refresh_token": format!("r{n}"),
        "expires_at": env::now_ms() + left,
    });
    env::set("drive:auth", &tokens.to_string());
}

#[test]
fn a_request_renews_the_sign_in_and_is_asked_once_more() {
    on_its_own("signed_tests::app", "ws://127.0.0.1:9/sync");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by a_request_renews_the_sign_in_and_is_asked_once_more"]
async fn app() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    drive_client::set_data_dir(dir);
    let server = Arc::new(Server::default());
    let at = server.clone().serve().await;
    let read = async |path: &str, body: Option<Vec<u8>>| {
        let url = format!("http://{at}{path}");
        auth::request("PUT", &url, None, body).await.map(|a| a.0)
    };

    let read = &read;

    // It ran out while the computer slept: a page of files asks at once.
    keep(&at, 0, -1_000.0);
    let files = (0..8).map(|i| {
        let path = format!("/blobs/{i}");
        async move { read(&path, None).await }
    });
    let answers = futures_util::future::join_all(files).await;
    assert_eq!(answers, vec![Some(200); 8]);
    assert_eq!(server.given.load(Ordering::SeqCst), 1, "renewed once");

    // The node takes it no more, though it has time left here: all that are
    // refused together wait for the one new token, and what was sent is sent
    // again whole.
    *server.good.lock().unwrap() = "another".into();
    server.slow.store(300, Ordering::SeqCst);
    let files = (0..8).map(|i| {
        let path = format!("/blobs/{i}");
        async move { read(&path, Some(vec![b'x'; 9_000])).await }
    });
    let answers = futures_util::future::join_all(files).await;
    assert_eq!(answers, vec![Some(200); 8]);
    assert_eq!(server.given.load(Ordering::SeqCst), 2);

    // What is refused with a new token too is refused, and the issuer is
    // left alone.
    server.refused.store(0, Ordering::SeqCst);
    for _ in 0..3 {
        assert_eq!(read("/never", None).await, Some(401));
    }
    assert_eq!(server.given.load(Ordering::SeqCst), 2);
    assert_eq!(server.refused.load(Ordering::SeqCst), 3);

    // Who asked is gone before the issuer has answered: the new sign-in is
    // kept all the same.
    keep(&at, 2, -1_000.0);
    let asked = tokio::time::timeout(Duration::from_millis(100), read("/blobs/y", None));
    assert!(asked.await.is_err(), "the issuer is slow");
    assert_eq!(read("/blobs/y", None).await, Some(200));
    assert_eq!(server.given.load(Ordering::SeqCst), 3);
    assert_eq!(server.misused.load(Ordering::SeqCst), 0);
}

#[test]
fn a_sign_in_ends_only_when_nobody_renewed_it() {
    on_its_own("signed_tests::late", "ws://127.0.0.1:9/sync");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by a_sign_in_ends_only_when_nobody_renewed_it"]
async fn late() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    drive_client::set_data_dir(dir);
    let server = Arc::new(Server::default());
    server.given.store(5, Ordering::SeqCst);
    *server.good.lock().unwrap() = "t5".into();
    let at = server.clone().serve().await;

    // Another window (without locks: a plain http address) used up the
    // refresh token, and says so a second later.
    keep(&at, 4, -1_000.0);
    let (answer, ()) = tokio::join!(auth::refresh(0.0), async {
        drive_client::sleep(1_000).await;
        keep(&at, 5, 600_000.0);
    });
    assert_eq!(answer, auth::Refresh::Ready("t5".into()));
    assert!(auth::is_renewable());
    assert_eq!(server.misused.load(Ordering::SeqCst), 1);

    // Nobody says anything: it has ended.
    keep(&at, 4, -1_000.0);
    assert_eq!(auth::refresh(0.0).await, auth::Refresh::SignedOut);
    assert!(!auth::is_renewable());
}

fn token_of(sub: &str) -> String {
    let claims = serde_json::json!({ "iss": "https://id.example", "sub": sub });
    format!("h.{}.s", auth::base64_url(claims.to_string().as_bytes()))
}

#[test]
fn nothing_goes_out_as_somebody_else() {
    on_its_own("signed_tests::another", "ws://127.0.0.1:9/sync");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by nothing_goes_out_as_somebody_else"]
async fn another() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    drive_client::set_data_dir(dir);
    let server = Arc::new(Server::default());
    let at = server.clone().serve().await;
    let sign_in = |token: &str| {
        *server.good.lock().unwrap() = token.to_string();
        let tokens = serde_json::json!({
            "issuer": format!("http://{at}"),
            "client_id": "drive",
            "access_token": token,
            "refresh_token": "r0",
            "expires_at": env::now_ms() + 600_000.0,
        });
        env::set("drive:auth", &tokens.to_string());
    };
    let url = format!("http://{at}/blobs/x");
    let send = async || {
        let answer = auth::request("PUT", &url, None, Some(vec![b'x'; 9])).await;
        answer.map(|a| a.0)
    };

    let (mia, sam) = (token_of("mia"), token_of("sam"));
    sign_in(&mia);
    auth::begin_as(Some(&mia));
    assert_eq!(send().await, Some(200));

    // Signed out, then somebody else signs in where this app keeps it: the
    // node would take their token, and is not even asked.
    env::remove("drive:auth");
    assert_eq!(send().await, Some(401));
    assert!(!auth::is_another());
    sign_in(&sam);
    assert_eq!(send().await, Some(401));
    assert_eq!(auth::refresh(0.0).await, auth::Refresh::SignedOut);
    assert!(auth::is_another() && auth::token().is_none());
    assert_eq!(server.refused.load(Ordering::SeqCst), 0, "nothing was sent");
    assert!(env::get("drive:auth").is_some(), "theirs stays theirs");

    // A job of the first person's still runs when a phone's app starts over
    // in the same process: neither it, nor one it begins then, is theirs.
    sign_in(&mia);
    let (go, wait) = futures_channel::oneshot::channel::<()>();
    let job = auth::as_begun(async {
        let first = send().await;
        wait.await.unwrap();
        (first, send().await, auth::as_begun(send()).await)
    });
    let ((first, next, begun_later), ()) = tokio::join!(job, async {
        drive_client::sleep(300).await;
        sign_in(&sam);
        auth::anybody();
        auth::begin_as(Some(&sam));
        go.send(()).unwrap();
    });
    assert_eq!(
        (first, next, begun_later),
        (Some(200), Some(401), Some(401))
    );
    assert_eq!(server.refused.load(Ordering::SeqCst), 0, "nothing was sent");
    assert_eq!(send().await, Some(200), "sam's own is");
    auth::anybody();
    auth::begin_as(Some(&mia));

    // The same person again goes on; begun anew, it is whoever is there.
    sign_in(&mia);
    assert_eq!(send().await, Some(200));
    sign_in(&sam);
    auth::anybody();
    auth::begin_as(None);
    assert_eq!(send().await, Some(200));
    assert!(!auth::is_another());
}

const NODE: &str = "DRIVE_SIGNED_TEST_NODE";

#[test]
fn two_apps_on_one_sign_in_renew_it_once() {
    on_its_own("signed_tests::both", "ws://127.0.0.1:9/sync");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by two_apps_on_one_sign_in_renew_it_once"]
async fn both() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    drive_client::set_data_dir(dir);
    let server = Arc::new(Server::default());
    server.slow.store(1_500, Ordering::SeqCst);
    let at = server.clone().serve().await;
    keep(&at, 0, -1_000.0);
    let apps: Vec<_> = (0..3)
        .map(|_| {
            std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "signed_tests::one_of_both", "--ignored"])
                .env(NODE, &at)
                .spawn()
                .unwrap()
        })
        .collect();
    let done = tokio::task::spawn_blocking(|| {
        let ends = apps.into_iter().map(|mut app| app.wait().unwrap());
        ends.map(|end| end.success()).collect::<Vec<_>>()
    });
    assert_eq!(done.await.unwrap(), [true; 3]);
    assert_eq!(server.given.load(Ordering::SeqCst), 1);
    assert_eq!(server.misused.load(Ordering::SeqCst), 0);
    assert_eq!(auth::refresh(0.0).await, auth::Refresh::Ready("t1".into()));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by both"]
async fn one_of_both() {
    let (Some(dir), Ok(at)) = (std::env::var_os(DIR), std::env::var(NODE)) else {
        return;
    };
    drive_client::set_data_dir(dir);
    let url = format!("http://{at}/blobs/x");
    let answer = auth::request("GET", &url, None, None).await;
    assert_eq!(answer.map(|a| a.0), Some(200));
}
