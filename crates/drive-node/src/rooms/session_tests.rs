//! A live connection's sign-in, asked about again (drive#56), and what a
//! connected peer may not pretend to be.

use std::sync::Arc;
use std::time::Duration;

use drive_proto::{ToClient, ToNode};
use tokio::sync::mpsc;
use tokio_stream_shim::Incoming;

use super::{Rooms, session, session_end};
use crate::auth::tests::jwt;
use crate::auth::{Auth, Principal};

/// A minimal `Stream` over an mpsc receiver (no tokio-stream dependency).
mod tokio_stream_shim {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    pub struct Incoming(pub tokio::sync::mpsc::UnboundedReceiver<drive_proto::ToNode>);

    impl futures::Stream for Incoming {
        type Item = drive_proto::ToNode;
        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.0.poll_recv(cx)
        }
    }
}

const FAST: Duration = Duration::from_millis(50);

fn person(who: &str, orgs: &[&str]) -> Principal {
    Principal {
        who: who.into(),
        orgs: orgs.iter().map(|o| o.to_string()).collect(),
        all: false,
    }
}

/// An issuer that refuses every token (as it does an expired or revoked one).
async fn refusing_issuer() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = axum::Router::new().fallback(|| async { axum::http::StatusCode::UNAUTHORIZED });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn rooms(dir: &std::path::Path, issuer: String) -> Arc<Rooms> {
    let store = crate::store::Store::open(&dir.join("drive.db"))
        .await
        .unwrap();
    Arc::new(Rooms::new(store, Auth::new(Some(issuer))))
}

struct Client {
    send: mpsc::UnboundedSender<ToNode>,
    recv: mpsc::UnboundedReceiver<ToClient>,
    done: tokio::task::JoinHandle<super::ConnectionEnd>,
}

impl Client {
    async fn connect(rooms: &Arc<Rooms>, token: &str, recheck: Duration) -> Client {
        let (send, rx) = mpsc::unbounded_channel();
        let (out, recv) = mpsc::unbounded_channel();
        let done = tokio::spawn(session(rooms.clone(), Incoming(rx), out, false, recheck));
        let mut c = Client { send, recv, done };
        c.send(ToNode::Hello {
            version: drive_proto::VERSION,
            name: "t".into(),
            token: Some(token.into()),
        });
        assert!(matches!(c.next().await, ToClient::Welcome { .. }));
        c
    }

    fn send(&self, m: ToNode) {
        self.send.send(m).unwrap();
    }

    async fn next(&mut self) -> ToClient {
        tokio::time::timeout(Duration::from_secs(5), self.recv.recv())
            .await
            .expect("an answer in time")
            .expect("the session is still sending")
    }

    async fn join(&mut self, doc: &str) {
        self.send(ToNode::Join {
            doc: doc.into(),
            version_vector: Vec::new(),
        });
        assert!(matches!(self.next().await, ToClient::Synced { .. }));
    }

    /// The session ends by itself, after saying `why`, for the reason
    /// `end` (what the node logs).
    async fn ended(mut self, why: &str, end: super::Ended) {
        assert!(
            matches!(self.next().await, ToClient::Error { message } if message == why),
            "expected {why}"
        );
        let logged = tokio::time::timeout(Duration::from_secs(5), self.done)
            .await
            .expect("the session ended")
            .unwrap();
        assert_eq!(logged.ended, end);
    }
}

async fn peers_of(rooms: &Rooms, doc: &str) -> usize {
    rooms.sync.peers_in(doc).await
}

#[tokio::test]
async fn an_expired_or_revoked_sign_in_ends_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    rooms.auth.remember("t", person("alice", &["a"])).await;
    let mut c = Client::connect(&rooms, "t", FAST).await;
    c.join("a/notes").await;
    assert_eq!(peers_of(&rooms, "a/notes").await, 1);
    // The issuer's minute is up and it no longer accepts the token.
    rooms.auth.forget("t").await;
    c.ended("sign in", super::Ended::SignInExpired).await;
    assert_eq!(peers_of(&rooms, "a/notes").await, 0);
}

#[tokio::test]
async fn leaving_an_org_ends_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    rooms.auth.remember("t", person("alice", &["a", "b"])).await;
    let mut c = Client::connect(&rooms, "t", FAST).await;
    c.join("a/notes").await;
    rooms.auth.remember("t", person("alice", &["b"])).await;
    c.ended("access changed: reconnect", super::Ended::AccessNarrowed)
        .await;
    assert_eq!(peers_of(&rooms, "a/notes").await, 0);
}

#[tokio::test]
async fn gaining_an_org_or_an_unreachable_issuer_keeps_it() {
    let dir = tempfile::tempdir().unwrap();
    // Nothing listens on port 9: the issuer cannot be asked.
    let rooms = rooms(dir.path(), "http://127.0.0.1:9".into()).await;
    rooms.auth.remember("t", person("alice", &["a"])).await;
    let mut c = Client::connect(&rooms, "t", FAST).await;
    rooms.auth.remember("t", person("alice", &["a", "b"])).await;
    tokio::time::sleep(FAST * 3).await;
    // Now in b too: its documents open.
    c.join("b/notes").await;
    rooms.auth.forget("t").await;
    tokio::time::sleep(FAST * 3).await;
    c.join("a/notes").await;
    assert!(!c.done.is_finished());
}

/// The issuer takes its time over a sign-in: the connection goes on, and
/// ends when the answer is no.
#[tokio::test]
async fn a_slow_issuer_holds_nothing_up() {
    const SLOW: Duration = Duration::from_secs(2);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(|| async {
        tokio::time::sleep(SLOW).await;
        axum::http::StatusCode::UNAUTHORIZED
    });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), issuer).await;
    rooms.auth.remember("t", person("alice", &["a"])).await;
    let mut c = Client::connect(&rooms, "t", FAST).await;
    rooms.auth.forget("t").await;
    tokio::time::sleep(FAST * 4).await;
    // It is being asked now.
    let began = std::time::Instant::now();
    c.join("a/notes").await;
    c.join("a/more").await;
    assert!(began.elapsed() < SLOW / 2, "{:?}", began.elapsed());
    c.ended("sign in", super::Ended::SignInExpired).await;
    assert_eq!(peers_of(&rooms, "a/notes").await, 0);
}

#[tokio::test]
async fn another_org_cannot_register_as_an_orgs_agent() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    // Org a shares a project with b: b may read a's registry, not be its agent.
    rooms
        .edit("a/drive:space", "t", |d| {
            let p = drive_files::projects::add_project(d, "Song", "MusicRecording").unwrap();
            drive_files::projects::share_with_org(d, &p, "b", true).unwrap();
        })
        .await
        .unwrap();
    rooms.auth.remember("tb", person("bob", &["b"])).await;
    assert!(rooms.may(&person("bob", &["b"]), "a/drive:space").await);
    let mut c = Client::connect(&rooms, "tb", Duration::from_secs(3600)).await;
    c.send(ToNode::Agent {
        space: "a".into(),
        device: "pc".into(),
    });
    assert!(
        matches!(c.next().await, ToClient::Error { message } if message.starts_with("not allowed"))
    );
    assert!(rooms.agents_online("a").await.is_empty());
}

#[tokio::test]
async fn only_the_asked_agent_answers_a_fetch() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    rooms
        .edit("a/drive:space", "t", |d| {
            drive_files::space::add_location(
                d,
                &drive_files::space::Location {
                    id: "music".into(),
                    name: "music".into(),
                    device: "pc".into(),
                    path: "/m".into(),
                    volume: String::new(),
                    storage: String::new(),
                    mirror_of: String::new(),
                    index: String::new(),
                    files: 0,
                    bytes: 0,
                    built: 0,
                },
            )
            .unwrap();
        })
        .await
        .unwrap();
    rooms.auth.remember("ta", person("agent", &["a"])).await;
    rooms.auth.remember("tm", person("mallory", &["a"])).await;
    let hour = Duration::from_secs(3600);
    let mut agent = Client::connect(&rooms, "ta", hour).await;
    let spoofer = Client::connect(&rooms, "tm", hour).await;
    agent.send(ToNode::Agent {
        space: "a".into(),
        device: "pc".into(),
    });
    while !rooms.agent_online("a", "pc").await {
        tokio::task::yield_now().await;
    }
    let fetch = {
        let rooms = rooms.clone();
        tokio::spawn(async move { rooms.fetch("a", "music", "kick.wav").await })
    };
    let req = loop {
        if let ToClient::Fetch { req, .. } = agent.next().await {
            break req;
        }
    };
    spoofer.send(ToNode::Fetched {
        req,
        result: Ok("forged".into()),
    });
    tokio::time::sleep(FAST).await;
    agent.send(ToNode::Fetched {
        req,
        result: Ok("real".into()),
    });
    assert_eq!(fetch.await.unwrap().unwrap(), "real");
}

#[tokio::test]
async fn a_second_sign_in_on_one_connection_ends_it() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    rooms.auth.remember("t", person("alice", &["a"])).await;
    rooms.auth.remember("u", person("bob", &["b"])).await;
    let mut c = Client::connect(&rooms, "t", Duration::from_secs(600)).await;
    c.join("a/notes").await;
    c.send(ToNode::Hello {
        version: drive_proto::VERSION,
        name: "t".into(),
        token: Some("u".into()),
    });
    c.ended("already signed in: reconnect", super::Ended::SecondHello)
        .await;
    assert_eq!(peers_of(&rooms, "a/notes").await, 0);
}

/// What a device sends the node to add itself to its space's registry
/// (`drive join` without a code, signed in): the registry's own rule.
fn self_enrolment(device: &str, key: &str) -> Vec<u8> {
    let doc = loro::LoroDoc::new();
    let d = drive_files::space::Device {
        id: device.into(),
        name: device.into(),
        kind: "computer".into(),
        os: "linux".into(),
        roles: vec!["client".into()],
        approved_by: String::new(),
        added: 1,
    };
    drive_files::space::enrol(&doc, d, key, "account:u-1").unwrap();
    doc.commit();
    doc.export(loro::ExportMode::Snapshot).unwrap()
}

async fn device_listed(rooms: &Rooms, registry: &str, device: &str) -> bool {
    rooms
        .read(registry, |d| {
            drive_files::space::devices(d)
                .iter()
                .any(|x| x.id == device)
        })
        .await
}

#[tokio::test]
async fn a_signed_in_member_may_add_its_own_device_to_the_registry_and_an_anonymous_one_may_not() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    let registry = "a/drive:space";
    let hour = Duration::from_secs(3600);
    let enrolment = self_enrolment("vps", "7f3a5c1e");
    rooms.auth.remember("member", person("alice", &["a"])).await;
    rooms.auth.remember("outsider", person("bob", &["b"])).await;
    rooms.auth.remember("no-org", person("anon", &[])).await;

    // Signed in without being a member of the org, or of any: refused,
    // the registry stays as it was.
    for token in ["outsider", "no-org"] {
        let mut c = Client::connect(&rooms, token, hour).await;
        c.send(ToNode::Update {
            doc: registry.into(),
            bytes: enrolment.clone(),
        });
        assert!(
            matches!(c.next().await, ToClient::Error { message } if message.starts_with("not allowed")),
            "{token} was let write the registry"
        );
    }
    assert!(!device_listed(&rooms, registry, "vps").await);

    // No sign-in at all, from another computer: not even connected.
    let (send, rx) = mpsc::unbounded_channel();
    let (out, mut recv) = mpsc::unbounded_channel();
    let done = tokio::spawn(session(rooms.clone(), Incoming(rx), out, false, hour));
    send.send(ToNode::Hello {
        version: drive_proto::VERSION,
        name: "vps".into(),
        token: None,
    })
    .unwrap();
    assert!(matches!(recv.recv().await, Some(ToClient::Error { message }) if message == "sign in"));
    assert_eq!(done.await.unwrap().ended, super::Ended::SignInRefused);
    assert!(!device_listed(&rooms, registry, "vps").await);

    // A member of the org: accepted, and everyone who has the registry
    // open is told.
    let mut member = Client::connect(&rooms, "member", hour).await;
    member.join(registry).await;
    member.send(ToNode::Update {
        doc: registry.into(),
        bytes: enrolment,
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !device_listed(&rooms, registry, "vps").await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the member's own device is in the registry");
}

/// A JWT that expires `secs` from now (whole seconds, as `exp` is).
fn expiring_in(secs: u64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    jwt(&serde_json::json!({ "sub": "alice", "exp": now + secs }))
}

#[test]
fn a_session_ends_when_its_token_expires_and_not_before() {
    let at = tokio::time::Instant::now();
    let exp = std::time::UNIX_EPOCH + Duration::from_secs(1_900_000_000);
    let t = jwt(&serde_json::json!({ "exp": 1_900_000_000u64 }));
    let now = exp - Duration::from_secs(90);
    assert_eq!(
        session_end(Some(&t), now, at),
        Some(at + Duration::from_secs(90))
    );
    // Already expired: at once.
    let late = exp + Duration::from_secs(5);
    assert_eq!(session_end(Some(&t), late, at), Some(at));
    // An opaque token, or none, says nothing: only the re-check ends it.
    assert_eq!(session_end(Some("t"), now, at), None);
    assert_eq!(session_end(None, now, at), None);
}

#[tokio::test]
async fn a_token_that_expires_during_the_session_ends_it_without_waiting_for_the_recheck() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    let token = expiring_in(2);
    // The issuer's answer is still kept: only the expiry can end it.
    rooms.auth.remember(&token, person("alice", &["a"])).await;
    let started = std::time::Instant::now();
    let mut c = Client::connect(&rooms, &token, Duration::from_secs(3600)).await;
    c.join("a/notes").await;
    c.ended("sign in", super::Ended::SignInExpired).await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(peers_of(&rooms, "a/notes").await, 0);
}

/// drive#172: an agent's connection says, when it ends, which device it
/// was and why, so a device that keeps reconnecting is never silent.
#[tokio::test]
async fn an_agents_connection_says_which_device_it_was_when_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    rooms.auth.remember("ta", person("agent", &["a"])).await;
    let c = Client::connect(&rooms, "ta", Duration::from_secs(3600)).await;
    c.send(ToNode::Agent {
        space: "a".into(),
        device: "voyager".into(),
    });
    while !rooms.agent_online("a", "voyager").await {
        tokio::task::yield_now().await;
    }
    drop(c.send);
    let end = c.done.await.unwrap();
    assert_eq!(end.ended, super::Ended::Hangup);
    assert_eq!(end.agent, Some(("a".into(), "voyager".into())));
    assert_eq!(end.who.as_deref(), Some("agent"));
    assert_eq!(end.messages_in, 2);
    assert!(!rooms.agent_online("a", "voyager").await);
}

/// An agent that went away leaves when it was last here in the registry, for
/// its device only, and not while another connection of its is still open.
#[tokio::test]
async fn an_agent_that_goes_away_was_last_seen_then() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    rooms.auth.remember("ta", person("agent", &["a"])).await;
    let device = drive_files::space::Device {
        id: "laptop".into(),
        name: "Laptop".into(),
        kind: "laptop".into(),
        os: "linux".into(),
        roles: Vec::new(),
        approved_by: String::new(),
        added: 1,
    };
    let registry = "a/drive:space";
    rooms
        .edit(registry, "t", |d| {
            drive_files::space::add_device(d, &device).unwrap()
        })
        .await;
    let agent_of = async |id: &str| {
        let c = Client::connect(&rooms, "ta", Duration::from_secs(3600)).await;
        c.send(ToNode::Agent {
            space: "a".into(),
            device: id.into(),
        });
        while !rooms.agent_online("a", id).await {
            tokio::task::yield_now().await;
        }
        c
    };
    let hang_up = async |c: Client| {
        drop(c.send);
        c.done.await.unwrap();
    };
    let seen = async || rooms.read(registry, drive_files::space::last_seen).await;

    let before = drive_files::now_ms();
    let (first, other) = (agent_of("laptop").await, agent_of("not there").await);
    // It connects again before the old connection is found dead. (Messages
    // are taken in order: once it joined, the node knows it is the agent.)
    let mut second = agent_of("laptop").await;
    second.join("a/notes").await;
    hang_up(first).await;
    hang_up(other).await;
    assert!(seen().await.is_empty());
    hang_up(second).await;
    let seen = seen().await;
    assert!(seen["laptop"] >= before);
    assert_eq!(seen.len(), 1, "no device was made");
}

#[tokio::test]
async fn a_refused_sign_in_ends_the_connection_and_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    let (send, rx) = mpsc::unbounded_channel();
    let (out, mut recv) = mpsc::unbounded_channel();
    let done = tokio::spawn(session(
        rooms.clone(),
        Incoming(rx),
        out,
        false,
        Duration::from_secs(3600),
    ));
    send.send(ToNode::Hello {
        version: drive_proto::VERSION,
        name: "voyager".into(),
        token: Some("nobody".into()),
    })
    .unwrap();
    assert!(matches!(recv.recv().await, Some(ToClient::Error { message }) if message == "sign in"));
    let end = done.await.unwrap();
    assert_eq!(end.ended, super::Ended::SignInRefused);
    assert_eq!(end.name, "voyager");
}

/// A mirror's file its device cannot give comes from the location it
/// mirrors (Studio's setlists, asked of Starcommand's mirrors, were
/// refused "not shown").
#[tokio::test]
async fn a_mirror_s_file_comes_from_the_location_it_mirrors() {
    use axum::extract::{Path as UrlPath, Query, State};
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    let location = |id: &str, device: &str, mirror_of: &str| drive_files::space::Location {
        id: id.into(),
        name: id.into(),
        device: device.into(),
        path: format!("/{id}"),
        volume: String::new(),
        storage: String::new(),
        mirror_of: mirror_of.into(),
        index: String::new(),
        files: 0,
        bytes: 0,
        built: 0,
    };
    rooms
        .edit("a/drive:space", "t", |d| {
            drive_files::space::add_location(d, &location("songs", "pc", "")).unwrap();
            drive_files::space::add_location(d, &location("songs-mirror", "nas", "songs")).unwrap();
        })
        .await
        .unwrap();
    let blobs = drive_files::storage::StorageConfig::Fs {
        root: dir.path().join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    let hash = blobs.put(b"Crescendum".to_vec()).await.unwrap();
    let c = crate::catalog::Catalog {
        rooms: rooms.clone(),
        blobs,
        names: Default::default(),
        reports: Default::default(),
    };
    // The mirror's device (nas) is not connected; the original's is.
    rooms.auth.remember("ta", person("agent", &["a"])).await;
    let mut agent = Client::connect(&rooms, "ta", Duration::from_secs(3600)).await;
    agent.send(ToNode::Agent {
        space: "a".into(),
        device: "pc".into(),
    });
    while !rooms.agent_online("a", "pc").await {
        tokio::task::yield_now().await;
    }
    let query: std::collections::HashMap<String, String> = [(
        "path".to_string(),
        "Setlists/Crescendum.setlist".to_string(),
    )]
    .into();
    let got = tokio::spawn(crate::catalog::fetch(
        UrlPath(("a".to_string(), "songs-mirror".to_string())),
        State(c),
        Query(query),
        axum::http::HeaderMap::new(),
    ));
    let asked = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let ToClient::Fetch {
                req,
                location,
                path,
            } = agent.next().await
            {
                assert_eq!(path, "Setlists/Crescendum.setlist");
                break (req, location);
            }
        }
    })
    .await;
    let Ok((req, asked)) = asked else {
        let res = got.await.unwrap();
        panic!(
            "the location it mirrors was never asked; answered {}",
            res.status()
        );
    };
    assert_eq!(asked, "songs", "asked of the location it mirrors");
    agent.send(ToNode::Fetched {
        req,
        result: Ok(hash),
    });
    let res = got.await.unwrap();
    assert_eq!(res.status(), axum::http::StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(&body[..], b"Crescendum");
}

/// A tree file whose bytes this node does not hold (the node keeps the
/// tree, a library's files stay on the computers that have them) is brought
/// from the device whose working copy it is, not answered `404`; with that
/// device off, `503`; and a file in no working copy stays `404`.
#[tokio::test]
async fn a_tree_file_the_node_does_not_hold_comes_from_its_working_copys_device() {
    use axum::extract::{Query, State};
    use axum::http::StatusCode;
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    let blobs = drive_files::storage::StorageConfig::Fs {
        root: dir.path().join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    let chart = b"Verse: G C D".to_vec();
    // Its hash as the tree names it; the node's blobs have nothing under it.
    let hash = blobs.put(chart.clone()).await.unwrap();
    blobs.delete(&hash).await.unwrap();
    let location = |id: &str, device: &str, mirror_of: &str| drive_files::space::Location {
        id: id.into(),
        name: id.into(),
        device: device.into(),
        path: format!("/{id}"),
        volume: String::new(),
        storage: String::new(),
        mirror_of: mirror_of.into(),
        index: String::new(),
        files: 0,
        bytes: 0,
        built: 0,
    };
    let folder = std::sync::Mutex::new(String::new());
    rooms
        .edit("a/drive:files", "t", |d| {
            let studio = drive_files::tree::mkdir(d, None, "Studio").unwrap();
            let songs = drive_files::tree::mkdir(d, Some(studio), "Songs").unwrap();
            let hey = drive_files::tree::mkdir(d, Some(songs), "Hey").unwrap();
            let f = drive_files::tree::create_file(d, Some(hey), "chart.kf").unwrap();
            drive_files::tree::set_content(d, f, chart.len() as u64, &hash).unwrap();
            let loose = drive_files::tree::create_file(d, Some(songs), "loose.kf").unwrap();
            drive_files::tree::set_content(d, loose, chart.len() as u64, &hash).unwrap();
            *folder.lock().unwrap() = drive_files::tree::id_string(hey);
        })
        .await
        .unwrap();
    rooms
        .edit("a/drive:space", "t", |d| {
            drive_files::space::add_location(d, &location("songs", "pc", "")).unwrap();
            drive_files::space::add_location(d, &location("songs-mirror", "nas", "songs")).unwrap();
            drive_files::working::bind(
                d,
                &drive_files::working::WorkingCopy {
                    root: folder.lock().unwrap().clone(),
                    device: "pc".into(),
                    location: "songs".into(),
                    sub: "recital/hey".into(),
                    added: 1,
                },
            )
            .unwrap();
        })
        .await
        .unwrap();
    let c = crate::catalog::Catalog {
        rooms: rooms.clone(),
        blobs: blobs.clone(),
        names: Default::default(),
        reports: Default::default(),
    };
    let ask = |path: &str| {
        let query: std::collections::HashMap<String, String> = [
            ("space".to_string(), "a".to_string()),
            ("path".to_string(), path.to_string()),
        ]
        .into();
        crate::adopted::file(State(c.clone()), Query(query), axum::http::HeaderMap::new())
    };
    // No device is connected: told so (not "not found"); outside a working copy: not found.
    assert_eq!(
        ask("Studio/Songs/Hey/chart.kf").await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        ask("Studio/Songs/loose.kf").await.status(),
        StatusCode::NOT_FOUND
    );
    // The device is on: asked for the file where its working copy keeps it.
    rooms.auth.remember("ta", person("agent", &["a"])).await;
    let mut agent = Client::connect(&rooms, "ta", Duration::from_secs(3600)).await;
    agent.send(ToNode::Agent {
        space: "a".into(),
        device: "pc".into(),
    });
    while !rooms.agent_online("a", "pc").await {
        tokio::task::yield_now().await;
    }
    let got = tokio::spawn(ask("Studio/Songs/Hey/chart.kf"));
    let (req, asked, path) = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let ToClient::Fetch {
                req,
                location,
                path,
            } = agent.next().await
            {
                break (req, location, path);
            }
        }
    })
    .await
    .expect("the device whose working copy it is was asked");
    assert_eq!(
        (asked.as_str(), path.as_str()),
        ("songs", "recital/hey/chart.kf")
    );
    let put = blobs.put(chart.clone()).await.unwrap();
    agent.send(ToNode::Fetched {
        req,
        result: Ok(put),
    });
    let res = got.await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(&body[..], &chart[..]);
}

/// The device whose working copy a file is in may be behind the tree (the
/// newest save is on another one): its older version is not the answer, as
/// an edit of it would undo that save. Whoever keeps the version the tree
/// names is asked for it instead.
#[tokio::test]
async fn a_tree_file_is_never_answered_with_another_version() {
    use axum::extract::{Query, State};
    use axum::http::StatusCode;
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    let blobs = drive_files::storage::StorageConfig::Fs {
        root: dir.path().join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    let behind = blobs.put(b"Verse: G C D".to_vec()).await.unwrap();
    let newest = b"Verse: G C D Em".to_vec();
    let hash = drive_files::hash::of_bytes(&newest);
    let songs = rooms
        .edit("a/drive:files", "t", |d| {
            let songs = drive_files::tree::mkdir(d, None, "Songs").unwrap();
            let f = drive_files::tree::create_file(d, Some(songs), "chart.kf").unwrap();
            drive_files::tree::set_content(d, f, newest.len() as u64, &hash).unwrap();
            drive_files::tree::id_string(songs)
        })
        .await
        .unwrap();
    rooms
        .edit("a/drive:space", "t", |d| {
            drive_files::space::add_location(
                d,
                &drive_files::space::Location {
                    id: "songs".into(),
                    name: "songs".into(),
                    device: "pc".into(),
                    path: "/songs".into(),
                    volume: String::new(),
                    storage: String::new(),
                    mirror_of: String::new(),
                    index: String::new(),
                    files: 0,
                    bytes: 0,
                    built: 0,
                },
            )
            .unwrap();
            drive_files::working::bind(
                d,
                &drive_files::working::WorkingCopy {
                    root: songs.clone(),
                    device: "pc".into(),
                    location: "songs".into(),
                    sub: String::new(),
                    added: 1,
                },
            )
            .unwrap();
        })
        .await
        .unwrap();
    rooms.auth.remember("ta", person("agent", &["a"])).await;
    let mut agent = Client::connect(&rooms, "ta", Duration::from_secs(3600)).await;
    agent.send(ToNode::Agent {
        space: "a".into(),
        device: "pc".into(),
    });
    while !rooms.agent_online("a", "pc").await {
        tokio::task::yield_now().await;
    }
    // Its disk has the version before.
    tokio::spawn(async move {
        while let Some(m) = agent.recv.recv().await {
            if let ToClient::Fetch { req, .. } = m {
                agent.send(ToNode::Fetched {
                    req,
                    result: Ok(behind.clone()),
                });
            }
        }
    });
    let c = crate::catalog::Catalog {
        rooms: rooms.clone(),
        blobs: blobs.clone(),
        names: Default::default(),
        reports: Default::default(),
    };
    let ask = || {
        let query: std::collections::HashMap<String, String> = [
            ("space".to_string(), "a".to_string()),
            ("path".to_string(), "Songs/chart.kf".to_string()),
        ]
        .into();
        crate::adopted::file(State(c.clone()), Query(query), axum::http::HeaderMap::new())
    };
    assert_eq!(ask().await.status(), StatusCode::SERVICE_UNAVAILABLE);
    let on_disk = dir.path().join("keepers-copy");
    std::fs::write(&on_disk, &newest).unwrap();
    let keepers = Arc::new(Keepers {
        file: on_disk,
        asked: Default::default(),
    });
    assert!(rooms.blob_source.set(keepers.clone()).is_ok());
    let res = ask().await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(&body[..], &newest[..]);
    assert_eq!(*keepers.asked.lock().unwrap(), vec![hash.clone()]);
}

/// Devices that keep a file, through what runs beside the node: which
/// hashes it was asked for.
struct Keepers {
    file: std::path::PathBuf,
    asked: std::sync::Mutex<Vec<String>>,
}

impl super::BlobSource for Keepers {
    fn get<'a>(
        &'a self,
        hash: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<std::path::PathBuf, String>> {
        self.asked.lock().unwrap().push(hash.to_string());
        Box::pin(async move { Ok(self.file.clone()) })
    }
}

/// A tree file in no working copy (a setlist, a session) is brought by hash
/// from the devices that keep it, through what runs beside the node, and
/// kept here; one too big to keep is not asked for at all.
#[tokio::test]
async fn a_tree_file_in_no_working_copy_is_brought_by_hash_from_its_keepers() {
    use axum::extract::{Query, State};
    use axum::http::StatusCode;
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    let blobs = drive_files::storage::StorageConfig::Fs {
        root: dir.path().join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    let set = b"version 1\nname \"Sunday\"\n".to_vec();
    let hash = blobs.put(set.clone()).await.unwrap();
    blobs.delete(&hash).await.unwrap();
    let on_disk = dir.path().join("keepers-copy");
    std::fs::write(&on_disk, &set).unwrap();
    rooms
        .edit("a/drive:files", "t", |d| {
            let studio = drive_files::tree::mkdir(d, None, "Studio").unwrap();
            let sets = drive_files::tree::mkdir(d, Some(studio), "Setlists").unwrap();
            let f = drive_files::tree::create_file(d, Some(sets), "sunday.setlist").unwrap();
            drive_files::tree::set_content(d, f, set.len() as u64, &hash).unwrap();
            let big = drive_files::tree::create_file(d, Some(sets), "huge.wav").unwrap();
            drive_files::tree::set_content(d, big, 5 << 30, &"b".repeat(64)).unwrap();
        })
        .await
        .unwrap();
    let c = crate::catalog::Catalog {
        rooms: rooms.clone(),
        blobs: blobs.clone(),
        names: Default::default(),
        reports: Default::default(),
    };
    let ask = |path: &str| {
        let query: std::collections::HashMap<String, String> = [
            ("space".to_string(), "a".to_string()),
            ("path".to_string(), path.to_string()),
        ]
        .into();
        crate::adopted::file(State(c.clone()), Query(query), axum::http::HeaderMap::new())
    };
    // Nothing runs beside the node: not here, as before.
    assert_eq!(
        ask("Studio/Setlists/sunday.setlist").await.status(),
        StatusCode::NOT_FOUND
    );
    let keepers = Arc::new(Keepers {
        file: on_disk,
        asked: Default::default(),
    });
    assert!(rooms.blob_source.set(keepers.clone()).is_ok());
    let res = ask("Studio/Setlists/sunday.setlist").await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(&body[..], &set[..]);
    assert!(blobs.has(&hash).await.unwrap(), "kept on the node now");
    assert_eq!(*keepers.asked.lock().unwrap(), vec![hash.clone()]);
    // Served from the node's own blobs the second time.
    assert_eq!(
        ask("Studio/Setlists/sunday.setlist").await.status(),
        StatusCode::OK
    );
    assert_eq!(keepers.asked.lock().unwrap().len(), 1);
    // Five GB is a multitrack's size, not a setlist's: never pulled onto the node's disk.
    assert_eq!(
        ask("Studio/Setlists/huge.wav").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(keepers.asked.lock().unwrap().len(), 1);
}

/// Protocol 4 (docs/p2p.md): an agent from before says nothing of what it
/// speaks: it is version 3, still asked what version 3 had, and never
/// sent what it cannot decode; one that says `Speaks` is recorded and
/// asked the new things too.
#[tokio::test]
async fn agents_of_both_versions_and_what_each_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    rooms.auth.remember("t3", person("old", &["a"])).await;
    rooms.auth.remember("t4", person("new", &["a"])).await;
    let hour = Duration::from_secs(3600);
    let fresh = drive_proto::Browse::ProvideLocationFresh {
        location: "music".into(),
        path: "kick.wav".into(),
    };

    // Version 3: Hello says 3, no Speaks.
    let mut old = Client::connect(&rooms, "t3", hour).await;
    old.send(ToNode::Agent {
        space: "a".into(),
        device: "old-pc".into(),
    });
    while !rooms.agent_online("a", "old-pc").await {
        tokio::task::yield_now().await;
    }
    let sp = rooms.agent_speaks("a", "old-pc").await.unwrap();
    assert_eq!(sp, drive_proto::Speaking::default());
    assert_eq!(sp.version, 3);
    assert!(sp.outdated());
    // The new ask is refused at once, never sent.
    let got = rooms
        .browse("a", "old-pc", fresh.clone(), Duration::from_secs(5))
        .await;
    assert!(
        matches!(&got, Err(super::FetchError::Outdated(why)) if why.contains("update Drive")),
        "{got:?}"
    );
    // What version 3 had is still sent to it.
    let roots = {
        let rooms = rooms.clone();
        tokio::spawn(async move {
            rooms
                .browse(
                    "a",
                    "old-pc",
                    drive_proto::Browse::Roots,
                    Duration::from_secs(5),
                )
                .await
        })
    };
    let (req, ask) = loop {
        if let ToClient::Browse { req, ask } = old.next().await {
            break (req, ask);
        }
    };
    assert_eq!(
        ask,
        drive_proto::Browse::Roots,
        "the first browse it was sent"
    );
    old.send(ToNode::Browsed {
        req,
        result: Ok(drive_proto::Browsed::Roots(Vec::new())),
    });
    assert!(roots.await.unwrap().is_ok());
    assert!(
        old.recv.try_recv().is_err(),
        "nothing more was sent to the old agent"
    );

    // Version 4: Speaks after Agent.
    let mut new = Client::connect(&rooms, "t4", hour).await;
    new.send(ToNode::Agent {
        space: "a".into(),
        device: "new-pc".into(),
    });
    new.send(ToNode::Speaks {
        version: drive_proto::VERSION,
        capabilities: drive_proto::CAPABILITIES
            .iter()
            .map(|c| c.to_string())
            .collect(),
    });
    let sp = loop {
        match rooms.agent_speaks("a", "new-pc").await {
            Some(s) if s.capabilities.is_some() => break s,
            _ => tokio::task::yield_now().await,
        }
    };
    assert!(!sp.outdated() && sp.can(drive_proto::cap::REHASH));
    let asked = {
        let (rooms, fresh) = (rooms.clone(), fresh.clone());
        tokio::spawn(async move {
            rooms
                .browse("a", "new-pc", fresh, Duration::from_secs(5))
                .await
        })
    };
    let (req, ask) = loop {
        if let ToClient::Browse { req, ask } = new.next().await {
            break (req, ask);
        }
    };
    assert_eq!(ask, fresh);
    new.send(ToNode::Browsed {
        req,
        result: Err("no such file".into()),
    });
    assert!(matches!(
        asked.await.unwrap(),
        Err(super::FetchError::Refused(_))
    ));
    // Its build is in its presence; the old one does not say.
    let registry = drive_files::space_doc("a");
    new.join(&registry).await;
    new.send(ToNode::Presence {
        doc: registry,
        json: r#"{"hue":175,"data":{"device":"new-pc","build":"26.12.1"}}"#.into(),
    });
    let status = loop {
        let status = rooms.agent_status("a").await;
        if status[0]["build"].is_string() {
            break status;
        }
        tokio::task::yield_now().await;
    };
    assert_eq!(status[0]["build"], "26.12.1");
    assert!(status[1]["build"].is_null());
    assert_eq!(status.len(), 2);
    assert_eq!(status[0]["device"], "new-pc");
    assert_eq!(status[0]["protocol"], drive_proto::VERSION);
    assert!(status[0]["last_heard_ms"].as_i64().unwrap() > 0);
    assert!(rooms.agent_status("other").await.is_empty());
    let all = rooms.agents_speaking("a").await;
    assert_eq!(
        all.iter()
            .map(|(d, s)| (d.as_str(), s.version))
            .collect::<Vec<_>>(),
        [("new-pc", drive_proto::VERSION), ("old-pc", 3)]
    );
}

const LINK: &str = "0123456789abcdef-link";
const ROOM: &str = "a/studio:room:Studio/Songs/Paper Boats/Paper Boats.session";

/// Org `a`'s registry with a project of one song's folder and a link to it.
async fn a_link(rooms: &Rooms, level: drive_files::projects::Level, expires: i64) {
    use drive_files::projects::{self, Grant};
    use drive_files::tree;
    rooms
        .edit(&drive_files::space_doc("a"), "test", |d| {
            let project = projects::add_project(d, "Paper Boats", "").unwrap();
            projects::add_part(
                d,
                &project,
                "Song",
                projects::TREE,
                "Studio/Songs/Paper Boats",
            )
            .unwrap();
            let grant = Grant {
                level,
                person: String::new(),
                expires,
                download: true,
            };
            projects::add_share_grant(d, LINK, &project, &[], "test", &grant).unwrap();
        })
        .await
        .unwrap();
    rooms
        .edit(&drive_files::files_doc("a"), "test", |d| {
            let mut folder = None;
            for name in ["Studio", "Songs", "Paper Boats"] {
                folder = Some(tree::mkdir(d, folder, name).unwrap());
            }
            let song = tree::create_file(d, folder, "Paper Boats.session").unwrap();
            tree::set_content(d, song, 3, "abc").unwrap();
        })
        .await
        .unwrap();
}

/// `said` as the others hear it from a link's holder.
fn from_guest(link: drive_proto::GuestLevel, said: &str) -> String {
    drive_proto::GuestSays {
        link,
        said: said.into(),
    }
    .encode()
}

fn says(doc: &str, json: &str) -> ToNode {
    ToNode::Presence {
        doc: doc.into(),
        json: json.into(),
    }
}

#[tokio::test]
async fn a_links_holder_meets_the_others_and_the_node_says_what_they_may_do() {
    use drive_files::projects::{Level, remove_share};
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    a_link(&rooms, Level::View, 0).await;
    rooms.auth.remember("t", person("alice", &["a"])).await;
    let slow = Duration::from_secs(60);
    let mut alice = Client::connect(&rooms, "t", slow).await;
    alice.join(ROOM).await;
    let mut guest = Client::connect(&rooms, &drive_proto::link_token("a", LINK), slow).await;
    guest.join(ROOM).await;
    guest.send(says(ROOM, "\"hello\""));
    let ToClient::Presence { json, .. } = alice.next().await else {
        panic!("the guest is heard")
    };
    let view = drive_proto::GuestLevel::View;
    assert_eq!(json, Some(from_guest(view, "\"hello\"")));
    // What they say of a level themselves is only what they said. A carrier's
    // largest piece fits.
    let own = from_guest(drive_proto::GuestLevel::Edit, &"x".repeat(360 * 1024));
    guest.send(says(ROOM, &own));
    assert!(
        matches!(alice.next().await, ToClient::Presence { json: Some(j), .. } if j == from_guest(view, &own))
    );
    alice.send(says(ROOM, "\"welcome\""));
    assert!(
        matches!(guest.next().await, ToClient::Presence { json: Some(j), .. } if j == "\"welcome\"")
    );
    // Nothing else of the org: no other song, no registry, no listing or
    // titles, and nothing written.
    let join = |doc: &str| ToNode::Join {
        doc: doc.into(),
        version_vector: Vec::new(),
    };
    for refused in [
        join("a/studio:room:Studio/Songs/Harbor/Harbor.session"),
        join("a/studio:room:Studio/Songs/Paper Boats/../Harbor/Harbor.session"),
        join("a/studio:room:Studio/Songs/Paper Boats 2/x.session"),
        join("a/studio:room:Studio/Songs/Paper Boats/made up.session"),
        join("a/studio:room:Studio/Songs/Paper Boats"),
        says(ROOM, &"x".repeat(500 * 1024)),
        join("b/studio:room:Studio/Songs/Paper Boats/Paper Boats.session"),
        join(&drive_files::space_doc("a")),
        join("a/drive:files"),
        ToNode::Update {
            doc: ROOM.into(),
            bytes: Vec::new(),
        },
        ToNode::List {
            prefix: "a/".into(),
        },
        ToNode::ListSubscribe {
            prefix: "a/".into(),
        },
        ToNode::Titles {
            prefix: "a/".into(),
        },
        ToNode::Agent {
            space: "a".into(),
            device: "d".into(),
        },
        says("a/drive:files", "1"),
    ] {
        let what: String = format!("{refused:?}").chars().take(120).collect();
        guest.send(refused);
        assert!(
            matches!(guest.next().await, ToClient::Error { message } if message == "not allowed"),
            "{what}"
        );
    }
    // Taken back: they are out, though they said nothing more.
    rooms
        .edit(&drive_files::space_doc("a"), "test", |d| {
            remove_share(d, LINK).unwrap();
        })
        .await
        .unwrap();
    guest
        .ended("access changed: reconnect", super::Ended::AccessNarrowed)
        .await;
    assert!(matches!(
        alice.next().await,
        ToClient::Presence { json: None, .. }
    ));
}

#[tokio::test]
async fn a_link_run_out_or_changed_ends_there_and_then() {
    use drive_files::projects::{Level, share};
    let dir = tempfile::tempdir().unwrap();
    let rooms = rooms(dir.path(), refusing_issuer().await).await;
    a_link(&rooms, Level::Edit, 0).await;
    let mut guest = Client::connect(&rooms, &drive_proto::link_token("a", LINK), FAST).await;
    guest.join(ROOM).await;
    // Its time comes while nobody says anything.
    rooms
        .edit(&drive_files::space_doc("a"), "test", |d| {
            let project = share(d, LINK).unwrap().project;
            let grant = drive_files::projects::Grant {
                level: Level::Edit,
                person: String::new(),
                expires: 1,
                download: true,
            };
            drive_files::projects::add_share_grant(d, LINK, &project, &[], "test", &grant).unwrap();
        })
        .await
        .unwrap();
    guest
        .ended("access changed: reconnect", super::Ended::AccessNarrowed)
        .await;
    // Nor does it let anyone in any more, or one that never was.
    for token in [LINK, "0123456789abcdef-none"] {
        let (send, rx) = mpsc::unbounded_channel();
        let (out, mut recv) = mpsc::unbounded_channel();
        let done = tokio::spawn(session(rooms.clone(), Incoming(rx), out, false, FAST));
        send.send(ToNode::Hello {
            version: drive_proto::VERSION,
            name: "t".into(),
            token: Some(drive_proto::link_token("a", token)),
        })
        .unwrap();
        assert!(
            matches!(recv.recv().await, Some(ToClient::Error { message }) if message == "sign in")
        );
        assert_eq!(done.await.unwrap().ended, super::Ended::SignInRefused);
    }
}
