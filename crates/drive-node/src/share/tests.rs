//! Links end to end, through the node's own routes: Sam, of an org called
//! `band`, sends some of "Night Drive", and Dana, who has no sign-in,
//! opens what she was sent.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use drive_files::index::{IndexEntry, LocationIndex};
use drive_files::links::{self, Activity, Link, Scope, Spot, What, links_doc};
use drive_files::projects::{self, Available};
use drive_files::{space, tree};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

use crate::auth::Principal;
use crate::rooms::Rooms;

const SPACE: &str = "band";
const PHONE: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 19_0 like Mac OS X) Safari/604.1";
const MIXES: &str = "Night Drive/Mixes";
const V1: &str = "Night Drive/Mixes/Mix v1.wav";
const V2: &str = "Night Drive/Mixes/Mix v2.wav";
/// Its computer is off, and it is not kept on the node.
const BASS: &str = "Night Drive/Stems/bass.wav";
const DIARY: &str = "Private/diary.txt";
const CHART: &str = "Songs/Night Drive/chart.txt";

struct World {
    app: Router,
    rooms: Arc<Rooms>,
    project: String,
}

/// An answer, whole.
struct Said {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Said {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", self.text()))
    }

    /// The cookie of this name it sets, as a browser says it back.
    fn cookie(&self, name: &str) -> Option<String> {
        self.headers
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok()?.split(';').next())
            .find(|v| v.starts_with(&format!("{name}=")))
            .map(str::to_string)
    }
}

/// The bytes of a mix: more than one piece of the node's.
fn sound(path: &str) -> Vec<u8> {
    let n = path.bytes().fold(0, u8::wrapping_add);
    (0..(5u32 << 20)).map(|i| (i % 251) as u8 ^ n).collect()
}

/// Sam's computer, off: its index, and what of it the node keeps.
async fn desk(rooms: &Rooms, blobs: &drive_files::blob::BlobStore) {
    let mut entries = Vec::new();
    let mut kept = Vec::new();
    for (path, bytes, keep) in [
        (V1, sound(V1), true),
        (V2, sound(V2), true),
        (BASS, vec![1; 9], false),
        (DIARY, b"dear diary".to_vec(), true),
    ] {
        entries.push(IndexEntry {
            path: path.into(),
            dir: false,
            size: bytes.len() as u64,
            mtime: 1,
            sampled: String::new(),
        });
        if keep {
            let size = bytes.len() as i64;
            let hash = blobs.put(bytes).await.unwrap();
            let mtime = 1;
            kept.push((path, Available { hash, size, mtime }));
        }
    }
    let index = LocationIndex {
        location: "desk".into(),
        root: String::new(),
        built: 1,
        entries,
    };
    rooms.store.put_index(SPACE, &index).await.unwrap();
    rooms
        .edit(&drive_files::space_doc(SPACE), "t", |d| {
            let device = space::Device {
                id: "sams-tower".into(),
                name: "Sam's tower".into(),
                kind: "desktop".into(),
                os: "linux".into(),
                roles: Vec::new(),
                approved_by: "sam@example.com".into(),
                added: 1,
            };
            space::add_device(d, &device).unwrap();
            let location = space::Location {
                id: "desk".into(),
                name: "Music".into(),
                device: "sams-tower".into(),
                path: "/home/sam/Music".into(),
                volume: String::new(),
                storage: String::new(),
                mirror_of: String::new(),
                index: String::new(),
                files: 0,
                bytes: 0,
                built: 0,
            };
            space::add_location(d, &location).unwrap();
            for (path, a) in &kept {
                projects::set_available(d, "desk", path, Some(a)).unwrap();
            }
        })
        .await
        .unwrap();
}

async fn world(dir: &Path) -> World {
    let opts = crate::Options {
        issuer: Some("http://127.0.0.1:9".into()),
        no_iroh: true,
        no_backfill: true,
        ..Default::default()
    };
    let (app, rooms) = crate::build(dir, Vec::new(), opts).await;
    for (token, org) in [("sam", SPACE), ("kim", "elsewhere")] {
        let p = Principal {
            who: format!("{token}@example.com"),
            orgs: vec![org.to_string()],
            all: false,
        };
        rooms.auth.remember(token, p).await;
    }
    let blobs = drive_files::storage::StorageConfig::Fs {
        root: dir.join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    desk(&rooms, &blobs).await;
    let chart = blobs.put(b"Am F C G".to_vec()).await.unwrap();
    rooms
        .edit(&drive_files::files_doc(SPACE), "t", |d| {
            let songs = tree::mkdir(d, None, "Songs").unwrap();
            let song = tree::mkdir(d, Some(songs), "Night Drive").unwrap();
            let file = tree::create_file(d, Some(song), "chart.txt").unwrap();
            tree::set_content(d, file, 8, &chart).unwrap();
        })
        .await
        .unwrap();
    let project = rooms
        .edit(&drive_files::space_doc(SPACE), "t", |d| {
            let p = projects::add_project(d, "Night Drive", "MusicRecording").unwrap();
            projects::add_part(d, &p, "Mixes", "desk", MIXES).unwrap();
            p
        })
        .await
        .unwrap();
    World {
        app,
        rooms,
        project,
    }
}

async fn whole(res: Response) -> Said {
    let (status, headers) = (res.status(), res.headers().clone());
    let body = axum::body::to_bytes(res.into_body(), 64 << 20)
        .await
        .unwrap();
    Said {
        status,
        headers,
        body,
    }
}

/// A link's route, spaces in it encoded.
fn at(token: &str, what: &str) -> String {
    format!("/s/{SPACE}/{token}{}", what.replace(' ', "%20"))
}

/// Where a mix of a folder's link is downloaded.
fn mix(path: &str) -> String {
    format!("/file?part=f&path={path}")
}

fn names(shown: &Value) -> Vec<&str> {
    let files = shown["files"].as_array().unwrap();
    files.iter().map(|f| f["name"].as_str().unwrap()).collect()
}

fn zipped(said: &Said) -> zip::ZipArchive<std::io::Cursor<Vec<u8>>> {
    assert_eq!(said.status, StatusCode::OK, "{}", said.text());
    zip::ZipArchive::new(std::io::Cursor::new(said.body.to_vec())).unwrap()
}

impl World {
    async fn open(&self, req: Request<Body>) -> Response {
        self.app.clone().oneshot(req).await.unwrap()
    }

    /// What Dana's phone is answered.
    async fn get(&self, url: &str) -> Said {
        self.get_with(url, &[]).await
    }

    async fn get_with(&self, url: &str, headers: &[(&'static str, &str)]) -> Said {
        let mut req = Request::get(url).body(Body::empty()).unwrap();
        req.headers_mut()
            .insert(header::USER_AGENT, PHONE.parse().unwrap());
        for (name, value) in headers {
            req.headers_mut().insert(*name, value.parse().unwrap());
        }
        whole(self.open(req).await).await
    }

    /// What a member's app is answered, on their own computer.
    async fn app(&self, who: &str, method: Method, url: &str, body: Value) -> Said {
        self.app_at("127.0.0.1:8096", who, method, url, body).await
    }

    async fn app_at(&self, host: &str, who: &str, method: Method, url: &str, body: Value) -> Said {
        let req = Request::builder()
            .method(method)
            .uri(url)
            .header("host", host)
            .header("x-forwarded-proto", "https")
            .header("authorization", format!("Bearer {who}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        whole(self.open(req).await).await
    }

    /// Sam changes the link `token`; what the list says of it then.
    async fn change(&self, token: &str, more: Value) -> Value {
        let url = format!("/links/{SPACE}/{token}");
        let said = self.app("sam", Method::POST, &url, more).await;
        assert_eq!(said.status, StatusCode::OK, "{}", said.text());
        said.json()
    }

    /// The token of a link Sam makes.
    async fn link(&self, what: Value) -> String {
        let url = format!("/links/{SPACE}");
        let said = self.app("sam", Method::POST, &url, what).await;
        assert_eq!(said.status, StatusCode::CREATED, "{}", said.text());
        said.json()["token"].as_str().unwrap().to_string()
    }

    /// One to a file or folder of Sam's computer, `more` said of it.
    async fn link_to(&self, path: &str, more: Value) -> String {
        let mut what = json!({
            "scope": "path", "location": "desk", "path": path, "by": "Sam <sam@example.com>",
        });
        for (k, v) in more.as_object().unwrap() {
            what[k] = v.clone();
        }
        self.link(what).await
    }

    async fn list(&self) -> Vec<Value> {
        let url = format!("/links/{SPACE}");
        let said = self.app("sam", Method::GET, &url, Value::Null).await;
        assert_eq!(said.status, StatusCode::OK, "{}", said.text());
        said.json().as_array().unwrap().clone()
    }

    async fn shown(&self, token: &str) -> Value {
        let said = self.get(&at(token, "/data")).await;
        assert_eq!(said.status, StatusCode::OK, "{}", said.text());
        said.json()
    }

    async fn unlock(&self, token: &str, password: &str) -> Said {
        let req = Request::post(at(token, "/unlock"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(format!("password={password}")))
            .unwrap();
        whole(self.open(req).await).await
    }

    async fn put(&self, link: &Link) {
        self.rooms
            .edit(&links_doc(SPACE), "t", |d| links::put(d, link))
            .await
            .unwrap()
            .unwrap();
    }

    /// What came of a link, once `enough` is written down: a download is,
    /// a moment after its last byte.
    async fn came(&self, token: &str, enough: impl Fn(&Activity) -> bool) -> Activity {
        for _ in 0..500 {
            let came = self
                .rooms
                .read(&links_doc(SPACE), |d| links::activity(d, token))
                .await;
            if enough(&came) {
                return came;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("not enough came of the link");
    }
}

/// A link to the mixes that Sam made a while ago.
fn mixes(token: &str) -> Link {
    Link {
        token: token.into(),
        scope: Scope::Path,
        at: Spot {
            location: "desk".into(),
            path: MIXES.into(),
        },
        by: "Sam".into(),
        created: 1,
        download: true,
        ..Link::default()
    }
}

// ── what a link offers ──────────────────────────────────────────────────

#[tokio::test]
async fn a_folders_or_a_files_link_offers_it_and_nothing_beside_it() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let folder = w.link_to(MIXES, json!({ "to": "Dana" })).await;
    let v = w.shown(&folder).await;
    assert_eq!(names(&v), ["Mix v1.wav", "Mix v2.wav"]);
    assert_eq!(
        (v["title"].as_str(), v["by"].as_str()),
        (Some("Mixes"), Some("Sam"))
    );
    let f = &v["files"][0];
    assert_eq!([&f["part"], &f["path"], &f["folder"]], ["f", V1, ""]);
    assert_eq!([&f["media"], &f["stack"]], ["audio", ""]);
    assert_eq!([&f["ok"], &f["latest"]], [true, true]);

    let got = w.get(&at(&folder, &mix(V1))).await;
    assert_eq!(got.status, StatusCode::OK);
    assert_eq!(got.headers[header::CACHE_CONTROL], "no-store");
    assert!(got.body == sound(V1), "the whole file");
    for beside in [DIARY, "Night Drive/Mixes/../../Private/diary.txt"] {
        let said = w.get(&at(&folder, &mix(beside))).await;
        assert_eq!(said.status, StatusCode::NOT_FOUND, "{beside}");
    }

    let file = w.link_to(V2, json!({})).await;
    assert_eq!(names(&w.shown(&file).await), ["Mix v2.wav"]);
    let said = w.get(&at(&file, &mix(V1))).await;
    assert_eq!(said.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_tree_link_gives_the_trees_bytes_and_a_projects_its_parts() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let song = json!({ "scope": "tree", "path": "Songs/Night Drive", "by": "Sam" });
    let song = w.link(song).await;
    assert_eq!(names(&w.shown(&song).await), ["chart.txt"]);
    let got = w.get(&at(&song, &mix(CHART))).await;
    assert_eq!(got.text(), "Am F C G");

    let project = json!({ "project": w.project, "by": "Sam", "kinds": ["audio"] });
    let project = w.link(project).await;
    let v = w.shown(&project).await;
    assert_eq!(v["title"], "Night Drive");
    assert_eq!(names(&v), ["Mix v1.wav", "Mix v2.wav"]);
    assert_eq!(v["files"][0]["folder"], "Mixes");

    // The mixes are of no such kind.
    let other = json!({ "project": w.project, "by": "Sam", "kinds": ["scores"] });
    let other = w.link(other).await;
    assert!(names(&w.shown(&other).await).is_empty());
}

#[tokio::test]
async fn only_what_is_there_can_be_sent() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let path =
        |location: &str, path: &str| json!({ "scope": "path", "location": location, "path": path });
    for (what, status) in [
        (path("desk", "Night Drive/../Private"), 400),
        (path("desk", ".."), 400),
        (path("", MIXES), 400),
        (json!({ "scope": "path", "location": "desk" }), 400),
        (json!({ "scope": "tree", "path": "" }), 400),
        (json!({ "scope": "tree", "path": "Songs/../Songs" }), 400),
        (path("attic", MIXES), 404),
        (path("desk", "Night Drive/Lyrics"), 404),
        (json!({ "scope": "tree", "path": "Songs/Paper Boats" }), 404),
        (json!({ "scope": "project", "project": "none" }), 404),
        (json!({ "project": w.project, "expires": 1 }), 400),
        (json!({ "project": w.project, "to": "x".repeat(81) }), 400),
    ] {
        let url = format!("/links/{SPACE}");
        let said = w.app("sam", Method::POST, &url, what.clone()).await;
        assert_eq!(said.status.as_u16(), status, "{what}");
        assert!(said.json()["error"].is_string(), "{what}");
    }
    assert!(w.list().await.is_empty());
}

#[tokio::test]
async fn what_a_holder_reads_names_no_computer_no_address_and_no_secret() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let more = json!({ "note": "Bass is up a little", "comments": true, "approve": true });
    let token = w.link_to("Night Drive", more).await;
    let said = w.get(&at(&token, "/data")).await.text();
    assert!(said.contains("Bass is up a little") && said.contains("bass.wav"));
    for hidden in ["tower", "/home/sam", "desk", "example.com", "diary", &token] {
        assert!(!said.contains(hidden), "{hidden}: {said}");
    }
}

#[tokio::test]
async fn a_visit_uses_one_links_addresses() {
    use super::preview::tests::{blank, song};
    use drive_files::hash::{of_bytes, sampled_of};
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let blobs = drive_files::storage::StorageConfig::Fs {
        root: dir.path().join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    let mut entries = Vec::new();
    let mut keys = Vec::new();
    let pdf = "Visit/Score.pdf";
    let wav = "Visit/Mix.wav";
    for (path, bytes) in [(wav, song()), (pdf, blank(&[(300, 400)]))] {
        let size = bytes.len() as u64;
        let sampled = sampled_of(size, &[&bytes]);
        keys.extend([of_bytes(&bytes), sampled.clone()]);
        let hash = blobs.put(bytes).await.unwrap();
        entries.push(IndexEntry {
            path: path.into(),
            dir: false,
            size,
            mtime: 1,
            sampled,
        });
        w.rooms
            .edit(&drive_files::space_doc(SPACE), "t", |d| {
                projects::set_available(
                    d,
                    "desk",
                    path,
                    Some(&Available {
                        hash,
                        size: size as i64,
                        mtime: 1,
                    }),
                )
                .unwrap();
            })
            .await
            .unwrap();
    }
    w.rooms
        .store
        .put_index(
            SPACE,
            &LocationIndex {
                location: "desk".into(),
                root: String::new(),
                built: 2,
                entries,
            },
        )
        .await
        .unwrap();
    let token = w
        .link_to("Visit", json!({"comments":true,"approve":true}))
        .await;
    let check = |data: &[u8]| {
        let text = String::from_utf8_lossy(data).to_ascii_lowercase();
        for key in &keys {
            assert!(!text.contains(key));
        }
        for route in ["/blobs/", "/sidecar/", "/sidecars/", "/m/"] {
            assert!(!text.contains(route), "{route}");
        }
    };
    let inspect = |reply: &Said| {
        assert!(!reply.headers.contains_key(header::LOCATION));
        for value in reply.headers.values() {
            check(value.as_bytes());
        }
        check(&reply.body);
    };
    for (route, path) in [
        ("", wav),
        ("/data", wav),
        ("/grant", wav),
        ("/ready", wav),
        ("/file", wav),
        ("/comments", wav),
        ("/thumb", wav),
        ("/peaks", wav),
        ("/pages", pdf),
        ("/page", pdf),
        ("/zip", wav),
    ] {
        let url = at(&token, &format!("{route}?part=f&path={path}&n=0&w=256"));
        let reply = w.get(&url).await;
        assert_eq!(reply.status, StatusCode::OK, "{route}");
        inspect(&reply);
        if route == "/zip" {
            let mut archive = zipped(&reply);
            assert_eq!(archive.len(), 2);
            for i in 0..archive.len() {
                let mut file = archive.by_index(i).unwrap();
                check(file.name_raw());
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).unwrap();
                check(&bytes);
            }
        }
        if !matches!(route, "" | "/data" | "/grant" | "/zip") {
            let bad = w
                .get(&at(&token, &format!("{route}?part=f&path=missing")))
                .await;
            assert!(bad.status.is_client_error(), "{route}");
            inspect(&bad);
        }
    }
    let url = at(&token, &mix(wav));
    for (range, status) in [("bytes=0-3", 206), ("bytes=99999999-", 416)] {
        let reply = w.get_with(&url, &[("range", range)]).await;
        assert_eq!(reply.status, status);
        assert!(reply.headers.contains_key(header::ETAG));
        inspect(&reply);
    }
    for action in ["comments", "review"] {
        let body = json!({"part":"f","path":wav,"name":"Dana","body":"Good","state":"approved"});
        let req = Request::post(at(&token, &format!("/{action}")))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let reply = whole(w.open(req).await).await;
        assert!(reply.status.is_success(), "{action} {}", reply.text());
        inspect(&reply);
    }
    inspect(
        &w.get(&at(&token, &format!("/comments?part=f&path={wav}")))
            .await,
    );
}

// ── when it opens ───────────────────────────────────────────────────────

#[tokio::test]
async fn a_link_that_does_not_open_says_why_everywhere() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let used = links::Visit {
        id: "a".into(),
        at: 5,
        what: What::File,
        path: V1.into(),
        visitor: "x".into(),
        name: String::new(),
        done: true,
    };
    let back = mixes("taken-back-0123456789");
    let out = mixes("run-out-0123456789");
    let up = mixes("used-up-0123456789");
    w.put(&Link {
        revoked: 5,
        ..back.clone()
    })
    .await;
    w.put(&Link {
        expires: 5,
        ..out.clone()
    })
    .await;
    w.put(&Link {
        limit: 1,
        ..up.clone()
    })
    .await;
    w.rooms
        .edit(&links_doc(SPACE), "t", |d| {
            links::record(d, &up.token, &used)
        })
        .await
        .unwrap()
        .unwrap();
    for (token, status, words) in [
        (back.token.as_str(), 410, "Sam has taken this link back."),
        (
            out.token.as_str(),
            410,
            "This link expired on 1 January 1970. Ask Sam for a new one.",
        ),
        (
            up.token.as_str(),
            410,
            "This link has been used as many times as it allows.",
        ),
        (
            "nobodys-0123456789",
            404,
            "This link is not right. Check that all of it was copied.",
        ),
    ] {
        for what in ["", &mix(V1), "/zip", "/data", "/grant"] {
            let said = w.get(&at(token, what)).await;
            assert_eq!(said.status.as_u16(), status, "{token}{what}");
            assert!(said.text().contains(words), "{token}{what}");
            assert!(!said.text().contains("Mix v1"), "{token}{what}");
        }
        assert_eq!(w.get(&at(token, "/data")).await.json()["error"], words);
        // A browser that was sent to the file reads it on a page.
        let page = [("accept", "text/html,*/*")];
        let said = w.get_with(&at(token, &mix(V1)), &page).await;
        assert!(said.text().contains("<h1>"), "{token}");
    }
}

#[tokio::test]
async fn a_password_is_asked_for_once_and_guessed_at_slowly() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let token = w.link_to(MIXES, json!({ "password": "headlights" })).await;
    for what in ["", &mix(V1), "/zip", "/data", "/grant"] {
        let said = w.get(&at(&token, what)).await;
        assert_eq!(said.status, StatusCode::UNAUTHORIZED, "{what}");
        assert!(!said.text().contains("Mix v1"), "{what}");
    }
    let page = w.get(&at(&token, "")).await.text();
    assert!(page.contains("Sam sent you files") && page.contains("name=\"password\""));

    let wrong = w.unlock(&token, "taillights").await;
    assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);
    assert!(wrong.text().contains("That is not the password."));
    assert_eq!(wrong.cookie("drive_link"), None);
    let right = w.unlock(&token, "headlights").await;
    assert_eq!(right.status, StatusCode::SEE_OTHER);
    assert_eq!(right.headers["location"], at(&token, ""));
    let cookie = right.cookie("drive_link").expect("it is remembered");
    let known = [("cookie", cookie.as_str())];
    let said = w.get_with(&at(&token, "/data"), &known).await;
    assert_eq!(names(&said.json()), ["Mix v1.wav", "Mix v2.wav"]);
    let other = w.link_to(V2, json!({ "password": "headlights" })).await;
    let said = w.get_with(&at(&other, "/data"), &known).await;
    assert_eq!(said.status, StatusCode::UNAUTHORIZED, "another link's");

    // The fifth wrong one was the last for this minute.
    for _ in 0..4 {
        let said = w.unlock(&token, "taillights").await;
        assert_eq!(said.status, StatusCode::UNAUTHORIZED);
    }
    let said = w.unlock(&token, "headlights").await;
    assert_eq!(said.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(said.text().contains("Too many tries. Wait a minute."));

    // The org sees that there is one, and takes it off.
    let row = w.change(&token, json!({ "to": "Dana" })).await;
    assert_eq!(row["locked"], true);
    assert!(!row.to_string().contains("pbkdf2"));
    let row = w.change(&token, json!({ "password": "" })).await;
    assert_eq!(row["locked"], false);
    assert_eq!(names(&w.shown(&token).await).len(), 2);
}

// ── what came of it ─────────────────────────────────────────────────────

#[tokio::test]
async fn a_limit_counts_the_downloads_that_arrived() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let token = w.link_to(V1, json!({ "limit": 1 })).await;
    let url = at(&token, &mix(V1));
    assert_eq!(w.shown(&token).await["left"], 1);

    // On show, listened to, its first bytes looked at, and a download cut
    // short.
    assert_eq!(
        w.get(&format!("{url}&inline=1")).await.status,
        StatusCode::FORBIDDEN
    );
    let said = w.get(&format!("{url}&inline=1&played=1")).await;
    assert_eq!(said.status, StatusCode::NO_CONTENT);
    let head = w.get_with(&url, &[("range", "bytes=0-99")]).await;
    assert_eq!(head.status, StatusCode::RANGE_NOT_SATISFIABLE);
    let res = w
        .open(Request::get(&url).body(Body::empty()).unwrap())
        .await;
    assert_eq!(w.get(&url).await.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        w.get(&at(&token, "/zip")).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    let mut body = res.into_body();
    body.frame().await.unwrap().unwrap();
    drop(body);
    let came = w.came(&token, |a| a.visits.len() == 2).await;
    let mut what: Vec<_> = came
        .visits
        .iter()
        .map(|v| (v.what.as_str(), v.done))
        .collect();
    what.sort();
    assert_eq!(what, [("file", false), ("play", true)]);
    assert_eq!(came.downloads, 0);
    assert_eq!(w.shown(&token).await["left"], 1);

    // The second half of it is the end of a whole one.
    let rest = w.get_with(&url, &[("range", "bytes=2621440-")]).await;
    assert_eq!(rest.status, StatusCode::PARTIAL_CONTENT);
    let came = w.came(&token, |a| a.downloads == 1).await;
    assert!(came.last_download > 0);
    for what in ["", &mix(V1), "/zip"] {
        let said = w.get(&at(&token, what)).await;
        assert_eq!(said.status, StatusCode::GONE, "{what}");
    }
    assert_eq!(w.list().await[0]["state"], "used");
    // One more is Sam's to give.
    assert_eq!(
        w.change(&token, json!({ "limit": 2 })).await["state"],
        "works"
    );
    assert_eq!(w.shown(&token).await["left"], 1);
}

#[tokio::test]
async fn an_open_is_written_down_once_a_visit() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let token = w.link_to(MIXES, json!({})).await;
    let first = w.get(&at(&token, "")).await;
    assert_eq!(first.status, StatusCode::OK);
    let phone = first.cookie("drive_guest").expect("the browser is known");
    let again = w
        .get_with(&at(&token, ""), &[("cookie", phone.as_str())])
        .await;
    assert_eq!(again.cookie("drive_guest"), None);
    let came = w.came(&token, |a| a.opens > 0).await;
    assert_eq!((came.opens, came.visits.len()), (1, 1));
    let id = phone.trim_start_matches("drive_guest=");
    assert_ne!(came.visits[0].visitor, id, "the browser's own to know");

    // Another browser is another visit; a chat's preview of it is none.
    w.get(&at(&token, "")).await;
    let chat = [("user-agent", "Slackbot-LinkExpanding 1.0")];
    let preview = w.get_with(&at(&token, ""), &chat).await;
    assert_eq!(preview.status, StatusCode::OK);
    assert_eq!(w.came(&token, |a| a.opens > 0).await.opens, 2);

    // Of a link that is not there, nothing is.
    let nobodys = "nobodys-0123456789";
    w.get(&at(nobodys, "")).await;
    assert_eq!(w.came(nobodys, |_| true).await, Activity::default());
    let row = &w.list().await[0];
    assert_eq!(row["activity"]["opens"], 2);
}

// ── the zip ─────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_zip_has_what_was_picked_or_everything_there_is() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let token = w.link_to("Night Drive", json!({})).await;
    let picked = format!("/zip?pick=f:{V2}");
    let mut z = zipped(&w.get(&at(&token, &picked)).await);
    assert_eq!(z.file_names().collect::<Vec<_>>(), [V2]);
    let mut got = Vec::new();
    z.by_name(V2).unwrap().read_to_end(&mut got).unwrap();
    assert!(got == sound(V2), "the whole file");

    let z = zipped(&w.get(&at(&token, "/zip")).await);
    let mut all: Vec<&str> = z.file_names().collect();
    all.sort();
    assert_eq!(all, ["MISSING.txt", V1, V2]);
    let came = w.came(&token, |a| a.downloads == 2).await;
    assert!(came.visits.iter().all(|v| v.what == What::Zip && v.done));

    let beside = format!("/zip?pick=f:{DIARY}");
    let said = w.get(&at(&token, &beside)).await;
    assert_eq!(said.status, StatusCode::NOT_FOUND);
    w.change(&token, json!({ "download": false })).await;
    for what in ["/zip", &picked, &mix(V1)] {
        let said = w.get(&at(&token, what)).await;
        assert_eq!(said.status, StatusCode::FORBIDDEN, "{what}");
        assert_eq!(said.text(), "This link does not allow downloads.");
    }
    // It is still played on the page.
    let said = w.get(&at(&token, &format!("{}&inline=1", mix(V1)))).await;
    assert_eq!(said.status, StatusCode::OK);
}

// ── the org's side ──────────────────────────────────────────────────────

#[tokio::test]
async fn an_orgs_links_are_its_members() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let token = w.link_to(MIXES, json!({})).await;
    let one = format!("/links/{SPACE}/{token}");
    let review = format!("/review/{SPACE}/{}", w.project);
    for (method, url) in [
        (Method::GET, format!("/links/{SPACE}")),
        (Method::POST, format!("/links/{SPACE}")),
        (Method::POST, one.clone()),
        (Method::DELETE, one.clone()),
        (Method::POST, format!("{one}/version")),
        (Method::GET, review),
    ] {
        let kim = w.app("kim", method.clone(), &url, json!({})).await;
        assert_eq!(kim.status, StatusCode::FORBIDDEN, "{method} {url}");
        let named = format!("{url}?space=elsewhere");
        let kim = w.app("kim", method.clone(), &named, json!({})).await;
        assert_eq!(kim.status, StatusCode::BAD_REQUEST, "{method} {named}");
        let req = Request::builder().method(method.clone()).uri(&url);
        let nobody = w.open(req.body(Body::empty()).unwrap()).await;
        assert_eq!(nobody.status(), StatusCode::UNAUTHORIZED, "{method} {url}");
    }
    let all = w.list().await;
    assert_eq!(all.len(), 1);
    assert_eq!(
        [&all[0]["token"], &all[0]["state"]],
        [token.as_str(), "works"]
    );
}

#[tokio::test]
async fn links_open_at_the_address_seen_from_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let url = format!("/links/{SPACE}");
    let what = json!({ "project": w.project });
    let make = |host: &'static str| w.app_at(host, "sam", Method::POST, &url, what.clone());
    let home = make("127.0.0.1:8096").await.json();
    assert_eq!(home["elsewhere"], false);
    let away = "https://drive.example.com/s/band/";
    for host in ["drive.example.com", "127.0.0.1:8096"] {
        let said = make(host).await.json();
        assert_eq!(said["elsewhere"], true, "{host}");
        let want = format!("{away}{}", said["token"].as_str().unwrap());
        assert_eq!(said["url"], want, "{host}");
    }
    let all = w.list().await;
    assert_eq!(all.len(), 3);
    for row in &all {
        assert!(row["url"].as_str().unwrap().starts_with(away), "{row}");
    }
}

#[tokio::test]
async fn a_link_is_changed_taken_back_and_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let more = json!({ "title": "The mixes", "to": "Dana", "limit": 3 });
    let token = w.link_to(MIXES, more).await;
    let row = w
        .change(&token, json!({ "note": "New ones soon", "comments": true }))
        .await;
    assert_eq!([&row["title"], &row["to"]], ["The mixes", "Dana"]);
    assert_eq!([&row["comments"], &row["download"]], [true, true]);
    assert_eq!(row["limit"], 3);
    assert_eq!(w.shown(&token).await["note"], "New ones soon");

    let url = format!("/links/{SPACE}/{token}");
    for _ in 0..2 {
        let said = w.app("sam", Method::DELETE, &url, Value::Null).await;
        assert_eq!(said.status, StatusCode::NO_CONTENT);
        let page = w.get(&at(&token, "")).await;
        assert_eq!(page.status, StatusCode::GONE);
    }
    assert_eq!(w.list().await[0]["state"], "taken back");
    let forget = format!("{url}?forget=1");
    let said = w.app("sam", Method::DELETE, &forget, Value::Null).await;
    assert_eq!(said.status, StatusCode::NO_CONTENT);
    assert!(w.list().await.is_empty());
    let page = w.get(&at(&token, "")).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
    let said = w.app("sam", Method::DELETE, &url, Value::Null).await;
    assert_eq!(said.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_later_version_is_on_the_same_link_and_comes_first() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let token = w.link_to(V1, json!({ "title": "The mix" })).await;
    let url = format!("/links/{SPACE}/{token}/version");
    let later = |path: &str| json!({ "location": "desk", "path": path });
    for (path, status) in [
        (V2, 200),
        (V2, 200),
        ("Night Drive/Mixes/../../Private/diary.txt", 400),
        ("Night Drive/Mixes/Mix v3.wav", 404),
    ] {
        let said = w.app("sam", Method::POST, &url, later(path)).await;
        assert_eq!(said.status.as_u16(), status, "{path}");
    }
    let v = w.shown(&token).await;
    assert_eq!(names(&v), ["Mix v2.wav", "Mix v1.wav"]);
    let (new, old) = (&v["files"][0], &v["files"][1]);
    assert_eq!([&new["v"], &new["versions"], &old["v"]], [2, 2, 1]);
    assert_eq!([&new["latest"], &old["latest"]], [true, false]);
    assert!(!new["stack"].as_str().unwrap().is_empty());
    assert_eq!(new["stack"], old["stack"]);
    assert_eq!([&new["folder"], &old["folder"]], ["", ""]);
    let file = format!("/file?part={}&path={V2}", new["part"].as_str().unwrap());
    let got = w.get(&at(&token, &file)).await;
    assert!(got.body == sound(V2), "its bytes");

    // A project's link has its files as they are.
    let project = w.link(json!({ "project": w.project })).await;
    let url = format!("/links/{SPACE}/{project}/version");
    let said = w.app("sam", Method::POST, &url, later(V2)).await;
    assert_eq!(said.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_share_of_the_registry_is_a_link_until_it_is_taken_back() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let token = "share-of-the-registry-0123456789";
    let registry = drive_files::space_doc(SPACE);
    w.rooms
        .edit(&registry, "t", |d| {
            projects::add_share(d, token, &w.project, &[], "Sam").unwrap();
        })
        .await
        .unwrap();
    let v = w.shown(token).await;
    assert_eq!([&v["title"], &v["by"]], ["Night Drive", "Sam"]);
    assert_eq!(names(&v), ["Mix v1.wav", "Mix v2.wav"]);
    w.get(&at(token, "")).await;
    let all = w.list().await;
    assert_eq!([&all[0]["old"], &all[0]["download"]], [true, true]);
    assert_eq!(all[0]["activity"]["opens"], 1);

    let url = format!("/links/{SPACE}/{token}");
    let to = json!({ "to": "Dana" });
    let said = w.app("sam", Method::POST, &url, to).await;
    assert_eq!(said.status, StatusCode::CONFLICT);
    let said = w.app("sam", Method::DELETE, &url, Value::Null).await;
    assert_eq!(said.status, StatusCode::NO_CONTENT);
    assert!(w.list().await.is_empty());
    let there = w.rooms.read(&registry, |d| projects::share(d, token));
    assert_eq!(there.await, None);
    let page = w.get(&at(token, "")).await;
    assert_eq!(page.status, StatusCode::NOT_FOUND);
}

/// A home endpoint with a real iroh provider and a tiny agent control channel.
async fn home(
    w: &World,
    dir: &Path,
    host: &Path,
    bytes: &[u8],
    protected: bool,
) -> (
    drive_transfer::Provider,
    tokio::task::JoinHandle<()>,
    String,
) {
    use drive_proto::{Browse, Browsed, ToClient, ToNode};
    let settings = drive_transfer::Settings {
        local_only: true,
        relay: None,
    };
    if w.rooms.transfer.get().is_none() {
        let t = Arc::new(
            crate::transfer::Transfer::start(host, &settings)
                .await
                .unwrap(),
        );
        assert!(w.rooms.transfer.set(t).is_ok());
    }
    let id = w.rooms.transfer.get().unwrap().fetcher.id();
    let peer =
        drive_transfer::Provider::start(&dir.join("home"), &settings, Arc::new(move |p| *p == id))
            .await
            .unwrap();
    let path = dir.join("tone.wav");
    std::fs::write(&path, bytes).unwrap();
    let file = peer.provide(&path).await.unwrap();
    let endpoint = drive_transfer::addr_to_string(&peer.addr());
    w.rooms
        .edit(&drive_files::space_doc(SPACE), "fixture", |d| {
            if protected {
                space::set_stay_home(d, "desk").unwrap();
            }
            space::set_endpoint(d, "sams-tower", &peer.id().to_string(), &endpoint).unwrap()
        })
        .await
        .unwrap();
    let hash = file.hash.clone();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (out, mut commands) = tokio::sync::mpsc::unbounded_channel();
    let incoming = futures::stream::poll_fn({
        let mut rx = rx;
        move |cx| rx.poll_recv(cx)
    });
    tokio::spawn(crate::rooms::session(
        w.rooms.clone(),
        incoming,
        out,
        false,
        Duration::from_secs(3600),
    ));
    tx.send(ToNode::Hello {
        version: drive_proto::VERSION,
        name: "home".into(),
        token: Some("sam".into()),
    })
    .unwrap();
    assert!(matches!(
        commands.recv().await,
        Some(ToClient::Welcome { .. })
    ));
    tx.send(ToNode::Agent {
        space: SPACE.into(),
        device: "sams-tower".into(),
    })
    .unwrap();
    tx.send(ToNode::Speaks {
        version: drive_proto::VERSION,
        capabilities: drive_proto::CAPABILITIES
            .iter()
            .map(|s| s.to_string())
            .collect(),
    })
    .unwrap();
    let task = tokio::spawn(async move {
        while let Some(cmd) = commands.recv().await {
            if let ToClient::Browse { req, ask } = cmd {
                assert!(
                    matches!(&ask, Browse::ProvideLocation{location,path} if (location=="desk" || location=="mirror") && path==BASS)
                        || matches!(&ask, Browse::Provide{path,..} if path==BASS)
                );
                let result = if !path.exists() {
                    Err(drive_proto::BROWSE_ENTRY_MISSING.to_string())
                } else if path.with_extension("busy").exists() {
                    Err("not readable here".to_string())
                } else {
                    Ok(Browsed::Provided(drive_proto::Provided {
                        hash: file.hash.clone(),
                        size: file.size,
                        mtime: file.mtime,
                        endpoint: endpoint.clone(),
                    }))
                };
                if tx.send(ToNode::Browsed { req, result }).is_err() {
                    break;
                }
            }
        }
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while !w
            .rooms
            .agent_speaks(SPACE, "sams-tower")
            .await
            .is_some_and(|s| s.can(drive_proto::cap::PROVIDE))
        {
            tokio::task::yield_now().await
        }
    })
    .await
    .unwrap();
    (peer, task, hash)
}

fn tone() -> Vec<u8> {
    let size = 16u32 << 20;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend((size + 36).to_le_bytes());
    bytes.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    bytes.extend(48000u32.to_le_bytes());
    bytes.extend(96000u32.to_le_bytes());
    bytes.extend(b"\x02\0\x10\0data");
    bytes.extend(size.to_le_bytes());
    for i in 0..size / 2 {
        bytes.extend((((i % 120) as i16 - 60) * 300).to_le_bytes())
    }
    bytes
}

fn no_audio(root: &Path, bytes: &[u8]) {
    for e in std::fs::read_dir(root).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            no_audio(&p, bytes)
        } else if p.is_file() {
            let data = std::fs::read(&p).unwrap();
            assert!(
                !data.windows(128).any(|part| part == &bytes[4096..4224]),
                "{}",
                p.display()
            );
        }
    }
}

#[tokio::test]
async fn home_serves_ranges_until_the_link_ends() {
    let host = tempfile::tempdir().unwrap();
    let device = tempfile::tempdir().unwrap();
    let w = world(host.path()).await;
    let bytes = tone();
    let token = w.link_to(BASS, json!({})).await;
    assert_eq!(w.shown(&token).await["files"][0]["ok"], false);
    let (peer, task, _) = home(&w, device.path(), host.path(), &bytes, true).await;
    let url = at(&token, &mix(BASS));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = w.app.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let res = client
        .get(format!("http://{addr}{url}"))
        .header("Range", "bytes=120-511")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 206);
    assert_eq!(&res.bytes().await.unwrap()[..], &bytes[120..512]);
    assert_eq!(w.get(&at(&token, &mix(DIARY))).await.status, 404);
    let mut body = w
        .open(Request::get(&url).body(Body::empty()).unwrap())
        .await
        .into_body();
    body.frame().await.unwrap().unwrap();
    // Hold the actual database writer. Access stops before the owner
    // gets a success response, even while the snapshot cannot be saved.
    let member = format!("/links/{SPACE}/{token}");
    let busy = w.rooms.store.hold_writes().await;
    let mut ending = std::pin::pin!(w.app("sam", Method::DELETE, &member, json!({})));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut ending)
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        assert!(body.frame().await.unwrap().is_err());
        assert_eq!(w.get(&url).await.status, 410);
    })
    .await
    .unwrap();
    drop(busy);
    assert_eq!(ending.await.status, 204);
    drop(body);
    assert_eq!(w.get(&url).await.status, 410);
    task.abort();
    peer.shutdown().await;
    server.abort();
    no_audio(host.path(), &bytes);
}

#[tokio::test]
async fn a_revision_belongs_to_one_link_and_resumes_there() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    for (path, bytes) in [(CHART, b"Am F C G".to_vec()), (V1, sound(V1))] {
        let body = if path == CHART {
            json!({"scope":"tree","path":path,"comments":true})
        } else {
            json!({"scope":"path","location":"desk","path":path,"comments":true})
        };
        let token = w.link(body.clone()).await;
        let other = w.link(body).await;
        let original = drive_files::hash::of_bytes(&bytes);
        let url = at(&token, &mix(path));
        let first = w.get_with(&url, &[("range", "bytes=0-3")]).await;
        assert_eq!(first.status, StatusCode::PARTIAL_CONTENT);
        let tag = first.headers["etag"].to_str().unwrap();
        let head = whole(
            w.open(Request::head(&url).body(Body::empty()).unwrap())
                .await,
        )
        .await;
        assert_eq!(head.status, StatusCode::OK);
        assert!(head.body.is_empty());
        let beyond = w.get_with(&url, &[("range", "bytes=999999999-")]).await;
        assert_eq!(beyond.status, StatusCode::RANGE_NOT_SATISFIABLE);
        for response in [head, beyond] {
            assert_eq!(response.headers["etag"], tag);
            assert!(!format!("{:?}", response.headers).contains(&original));
            assert!(!response.text().contains(&original));
        }
        let old = format!("\"{original}\"");
        let whole_again = w
            .get_with(&url, &[("range", "bytes=4-"), ("if-range", &old)])
            .await;
        assert_eq!(whole_again.status, StatusCode::OK);
        assert_eq!(&whole_again.body[..], &bytes);
        let rest = w
            .get_with(&url, &[("range", "bytes=4-"), ("if-range", tag)])
            .await;
        assert_eq!(rest.status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(&rest.body[..], &bytes[4..]);
        let fresh = w
            .get_with(
                &at(&other, &mix(path)),
                &[("range", "bytes=4-"), ("if-range", tag)],
            )
            .await;
        assert_eq!(fresh.status, StatusCode::OK);
        assert_ne!(fresh.headers["etag"], tag);
        for suffix in [
            "",
            "/data",
            "/comments",
            "/thumb",
            "/peaks",
            "/pages",
            "/page",
            "/zip",
            "/file",
        ] {
            let route = if suffix.is_empty() || suffix == "/data" || suffix == "/zip" {
                suffix.to_string()
            } else {
                format!("{suffix}?part=f&path={path}")
            };
            let response = w.get(&at(&token, &route)).await;
            assert!(!format!("{:?}", response.headers).contains(&original));
            assert!(!response.text().contains(&original));
        }
    }
}

#[tokio::test]
async fn a_large_folder_lists_notes_in_one_pass() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let entries = (0..10_000)
        .map(|n| IndexEntry {
            path: format!("{MIXES}/track-{n}.wav"),
            dir: false,
            size: 10,
            mtime: 1,
            sampled: String::new(),
        })
        .collect();
    let index = LocationIndex {
        location: "desk".into(),
        root: String::new(),
        built: 2,
        entries,
    };
    w.rooms.store.put_index(SPACE, &index).await.unwrap();
    let token = w.link_to(MIXES, json!({"comments":true})).await;
    use drive_spine::comments::{self, Anchor, New, Target};
    let link = links::id_of(&token);
    for n in 0..5 {
        let target = Target::Indexed {
            location: "desk".into(),
            path: format!("{MIXES}/track-{n}.wav"),
        };
        let doc = drive_proto::qualify(SPACE, &target.doc_id());
        w.rooms
            .edit(&doc, "t", |d| {
                comments::add_from(
                    d,
                    New {
                        author: "guest:D#1#k",
                        by: "Dana",
                        body: "Good",
                        anchor: Anchor::Whole,
                        version: "v1",
                        parent: None,
                    },
                    &link,
                    1,
                )
                .unwrap();
            })
            .await
            .unwrap();
    }
    let _trace =
        tracing::subscriber::set_default(tracing_subscriber::fmt().with_test_writer().finish());
    super::notes::SUMMARY_READS.set(0);
    let start = std::time::Instant::now();
    let listing = w.shown(&token).await;
    let elapsed_ms = start.elapsed().as_millis() as u64;
    let reads = super::notes::SUMMARY_READS.get();
    assert_eq!(reads, 5);
    assert_eq!(
        listing["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|f| f["notes"] == 1)
            .count(),
        5
    );
    assert_eq!(listing["files"].as_array().unwrap().len(), 10_000);
    tracing::info!(elapsed_ms, reads, "large listing ready");
}

#[tokio::test]
async fn the_same_chart_after_a_move() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let token = w.link(json!({"scope":"tree","path":CHART})).await;
    w.rooms
        .edit(&drive_files::files_doc(SPACE), "t", |d| {
            let id = tree::resolve(d, CHART).unwrap().unwrap().id;
            tree::rename(d, id, None, "New name.txt").unwrap();
            let parent = tree::resolve(d, "Songs/Night Drive").unwrap().unwrap().id;
            let other = tree::create_file(d, Some(parent), "chart.txt").unwrap();
            tree::set_content(d, other, 8, "other").unwrap();
        })
        .await
        .unwrap();
    let url = format!("/links/{SPACE}/{token}/version");
    let replacement = json!({"location":projects::TREE, "path":CHART});
    assert_eq!(
        w.app("sam", Method::POST, &url, replacement).await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(names(&w.shown(&token).await), ["New name.txt"]);
    assert_eq!(
        w.get(&at(&token, &mix("New name.txt"))).await.text(),
        "Am F C G"
    );
}

#[tokio::test]
async fn the_requests_of_a_visit_are_grouped_by_route() {
    // Capture spawned work as well as the request itself. The process-wide
    // subscriber and its callsite cache belong only to this visit.
    const VISIT: &str = "DRIVE_TEST_VISIT";
    if std::env::var_os(VISIT).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "share::tests::the_requests_of_a_visit_are_grouped_by_route",
            ])
            .env(VISIT, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    use tracing_subscriber::fmt::format::FmtSpan;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("visit.log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_span_events(FmtSpan::FULL)
        .with_writer(std::fs::File::create(&log).unwrap())
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    let w = world(dir.path()).await;
    let token = w.link_to(V1, json!({"comments":true,"approve":true})).await;
    let item = format!("?part=f&path={V1}");
    for suffix in [
        "",
        "/data",
        "/zip",
        "/grant",
        "/ready",
        "/comments",
        "/file",
        "/peaks",
        "/pages",
        "/page",
        "/thumb",
    ] {
        let url = at(&token, &format!("{suffix}{item}"));
        let reply = w.get(&url).await;
        if suffix.is_empty() {
            assert_eq!(reply.headers["referrer-policy"], "no-referrer");
        }
        let _ = w
            .get(&at(&token, &format!("{suffix}?part=gone&path=none")))
            .await;
    }
    let _ = w.unlock(&token, "words").await;
    for action in [
        "comments",
        "comments/edit",
        "comments/done",
        "comments/delete",
        "review",
    ] {
        let body = json!({"part":"f", "path":V1,"body":"Good","name":"Dana","id":"unknown","state":"approved"});
        let req = Request::post(at(&token, &format!("/{action}")))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let _ = whole(w.open(req).await).await;
    }
    let _ = w.list().await;
    let _ = w.change(&token, json!({"title":"Mix"})).await;
    let link = format!("/links/{SPACE}/{token}");
    let _ = w
        .app(
            "sam",
            Method::POST,
            &format!("{link}/version"),
            json!({"location":"desk","path":V2}),
        )
        .await;
    let _ = w.app("sam", Method::DELETE, &link, Value::Null).await;
    assert!(!w.get(&at(&token, "/data")).await.status.is_success());
    let signed = w
        .app(
            "sam",
            Method::POST,
            &format!("/media/sign?space={SPACE}"),
            json!({"hash":drive_files::hash::of_bytes(b"Am F C G")}),
        )
        .await
        .json();
    let media = signed["url"].as_str().unwrap();
    assert_eq!(w.get(media).await.status, StatusCode::OK);
    assert_eq!(
        w.get(&format!("{media}x")).await.status,
        StatusCode::FORBIDDEN
    );
    let captured = std::fs::read_to_string(log).unwrap();
    for route in ["/s/{}/{}", "/links/{}/{}", "/m/{}"] {
        assert!(captured.contains(route), "missing route {route}");
    }
    assert!(!captured.contains(&token));
    assert!(!captured.contains(media.strip_prefix("/m/").unwrap()));
}

#[tokio::test]
async fn review_from_home() {
    let host = tempfile::tempdir().unwrap();
    let device = tempfile::tempdir().unwrap();
    let w = world(host.path()).await;
    let bytes = tone();
    let (peer, task, hash) = home(&w, device.path(), host.path(), &bytes, true).await;
    let base = format!("/reviews/{SPACE}");
    let version = |id: &str| {
        json!({"id":id,"label":id,"rate":48000,"length":8000000,"start":0,
        "source":{"location":"desk","path":BASS,"hash":hash,"size":bytes.len(),"mime":"audio/wav"}})
    };
    let mut album = json!({"album":"album","title":"Example","password":"listen now","comments":true,
        "songs":[{"id":"one","title":"One","versions":[version("v2"),version("v1")]}]});
    let made = w.app("sam", Method::POST, &base, album.clone()).await;
    assert_eq!(made.status, 201, "{}", made.text());
    let grant = made.json();
    let member = format!("{base}/{}", grant["id"].as_str().unwrap());
    let guest = format!("{member}/guest");
    let login = format!("{guest}/session");
    assert_eq!(w.get(&guest).await.status, 401);
    assert_eq!(
        w.app(
            "sam",
            Method::POST,
            &login,
            json!({"secret":grant["secret"]})
        )
        .await
        .status,
        401
    );
    let session = w
        .app(
            "sam",
            Method::POST,
            &login,
            json!({"secret":grant["secret"],"password":"listen now"}),
        )
        .await;
    assert_eq!(session.status, 204, "{}", session.text());
    let cookie = session.cookie("drive_review").unwrap();
    let h = [("cookie", cookie.as_str())];
    let manifest = w.get_with(&guest, &h).await;
    assert!(manifest.cookie("drive_review").is_some());
    let validator = manifest.headers["etag"].to_str().unwrap();
    assert!(!manifest.headers.contains_key(header::CONTENT_ENCODING));
    let gzip = ("accept-encoding", "gzip");
    let packed = w.get_with(&guest, &[h[0], gzip]).await;
    assert_eq!(packed.status, 200);
    assert_eq!(packed.headers["content-encoding"], "gzip");
    assert!(packed.body.len() < manifest.body.len());
    assert_eq!(packed.headers["cache-control"], "no-store");
    assert_eq!(packed.headers["etag"], validator);
    let renewed = packed.cookie("drive_review").unwrap();
    let same = w
        .get_with(
            &guest,
            &[("cookie", &renewed), gzip, ("if-none-match", validator)],
        )
        .await;
    assert_eq!(same.status, 304);
    assert_eq!(same.headers["etag"], validator);
    assert_eq!(same.headers["cache-control"], "no-store");
    assert!(same.body.is_empty());
    assert!(same.cookie("drive_review").is_some());
    assert_eq!(
        w.get_with(&guest, &[("if-none-match", validator)])
            .await
            .status,
        401
    );
    assert_eq!(manifest.status, 200, "{}", manifest.text());
    assert_eq!(manifest.json()["songs"][0]["versions"][1]["online"], true);
    for word in [BASS, &hash, "sams-tower", "listen"] {
        assert!(!manifest.text().contains(word));
    }
    assert!(manifest.json().get("album").is_none());
    assert_eq!(manifest.json()["songs"][0]["versions"][0]["note"], "");
    let audio = format!("{guest}/audio/one/v2");
    for (range, expected) in [("bytes=1-2", 206), ("bytes=99999999-", 416)] {
        let got = w.get_with(&audio, &[h[0], gzip, ("range", range)]).await;
        assert!(!got.headers.contains_key(header::CONTENT_ENCODING));
        assert_eq!(got.status, expected);
        assert!(!format!("{:?}", got.headers).contains(&hash));
        assert_eq!(got.headers["cache-control"], "no-store");
    }
    assert_eq!(
        w.get_with(&format!("{guest}/audio/other/v2"), &h)
            .await
            .status,
        404
    );
    assert_eq!(
        w.get_with(&format!("{audio}?quality=lossless"), &h)
            .await
            .status,
        404
    );
    let file = device.path().join("tone.wav");
    let busy = file.with_extension("busy");
    std::fs::write(&busy, []).unwrap();
    assert_eq!(w.get_with(&audio, &h).await.status, 503);
    std::fs::remove_file(busy).unwrap();
    let moved = file.with_extension("moved");
    std::fs::rename(&file, &moved).unwrap();
    let missing = w.get_with(&audio, &[h[0], ("range", "bytes=0-0")]).await;
    assert_eq!(missing.status, 409);
    assert_eq!(missing.json(), json!({"error":"changed"}));
    let page = w
        .get_with(&guest, &[h[0], ("if-none-match", validator)])
        .await;
    assert_eq!(page.status, 200);
    assert_eq!(page.json()["songs"][0]["versions"][0]["changed"], true);
    std::fs::rename(moved, file).unwrap();
    assert_eq!(
        w.get_with(&audio, &[h[0], ("range", "bytes=0-0")])
            .await
            .status,
        206
    );
    assert!(
        w.get_with(&guest, &h).await.json()["songs"][0]["versions"][0]
            .get("changed")
            .is_none()
    );
    let entire = w.get_with(&audio, &h).await;
    assert_eq!(entire.status, 200);
    assert_eq!(&entire.body[..], bytes.as_slice());
    assert!(!format!("{:?}", entire.headers).contains(&hash));
    no_audio(host.path(), &bytes);
    let multiple = w
        .get_with(
            &audio,
            &[("cookie", cookie.as_str()), ("range", "bytes=0-1,8-9")],
        )
        .await;
    assert_eq!(multiple.status, 416);
    assert_eq!(
        multiple.headers["content-range"],
        format!("bytes */{}", bytes.len())
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = w.app.clone();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let res = client
        .get(format!("http://{addr}{audio}"))
        .header("cookie", &cookie)
        .header("range", "bytes=512-2047")
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 206);
    assert_eq!(&res.bytes().await.unwrap()[..], &bytes[512..2048]);
    album.as_object_mut().unwrap().remove("password");
    album["songs"][0]["versions"] = json!([version("v3"), version("v2")]);
    assert_eq!(
        w.app("sam", Method::PUT, &member, album.clone())
            .await
            .status,
        204
    );
    assert_eq!(
        w.get_with(&format!("{guest}/audio/one/v1"), &h)
            .await
            .status,
        404
    );
    let mut different = album.clone();
    different["songs"][0]["versions"][0] = version("different");
    different["songs"][0]["versions"][0]["source"]["size"] = json!(bytes.len() + 1);
    assert_eq!(
        w.app("sam", Method::PUT, &member, different).await.status,
        204
    );
    let mismatch = w
        .get_with(
            &format!("{guest}/audio/one/different"),
            &[h[0], ("range", "bytes=0-0")],
        )
        .await;
    assert_eq!(mismatch.status, 409);
    assert_eq!(mismatch.json()["error"], "changed");
    assert_eq!(
        w.get_with(&guest, &h).await.json()["songs"][0]["versions"][0]["changed"],
        true
    );
    assert_eq!(
        w.app("sam", Method::GET, &member, json!({})).await.json()["songs"][0]["versions"][0]["source"]
            ["changed"],
        true
    );
    assert_eq!(
        w.app("sam", Method::PUT, &member, album.clone())
            .await
            .status,
        204
    );
    let mut edited = album.clone();
    edited["songs"][0]["versions"][1] = version("v1");
    edited["songs"][0]["versions"][1]["start"] = json!(1);
    assert_eq!(w.app("sam", Method::PUT, &member, edited).await.status, 400);
    let open = || {
        w.open(
            Request::get(&audio)
                .header("cookie", &cookie)
                .body(Body::empty())
                .unwrap(),
        )
    };
    let before_disconnect = w.get_with(&guest, &h).await;
    let mut body = open().await.into_body();
    body.frame().await.unwrap().unwrap();
    task.abort();
    peer.shutdown().await;
    let incomplete = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(f) = body.frame().await {
            if f.is_err() {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(incomplete);
    tokio::time::timeout(Duration::from_secs(3), async {
        while w
            .rooms
            .agents_online(SPACE)
            .await
            .iter()
            .any(|d| d == "sams-tower")
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let new_state = w
        .get_with(
            &guest,
            &[
                h[0],
                (
                    "if-none-match",
                    before_disconnect.headers["etag"].to_str().unwrap(),
                ),
            ],
        )
        .await;
    assert_eq!(new_state.status, 200);
    assert_eq!(new_state.json()["songs"][0]["versions"][0]["online"], false);
    let note =
        json!({"song":"one","version":"v2","at":1200,"until":2400,"by":"Dana","body":"Here"});
    let posted = whole(
        w.open(
            Request::post(format!("{guest}/notes"))
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(note.to_string()))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(posted.status, 201, "{}", posted.text());
    let offline = w.get_with(&guest, &h).await.json();
    assert_eq!(offline["songs"][0]["versions"][0]["online"], false);
    assert_eq!(offline["threads"][0]["body"], "Here");
    assert_eq!(w.get_with(&audio, &h).await.status, 503);
    let (peer, task, _) = home(&w, device.path(), host.path(), &bytes, true).await;
    let mut body = open().await.into_body();
    body.frame().await.unwrap().unwrap();
    // Hold the actual database writer. Access stops before the owner
    // gets a success response, even while the snapshot cannot be saved.

    let busy = w.rooms.store.hold_writes().await;
    let mut ending = std::pin::pin!(w.app("sam", Method::DELETE, &member, json!({})));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut ending)
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(1), async {
        assert!(body.frame().await.unwrap().is_err());
        assert_eq!(w.get_with(&audio, &h).await.status, 410);
    })
    .await
    .unwrap();
    drop(busy);
    assert_eq!(ending.await.status, 204);
    drop(body);
    assert_eq!(w.get_with(&audio, &h).await.status, 410);
    task.abort();
    peer.shutdown().await;
    server.abort();
    no_audio(host.path(), &bytes);
}

#[tokio::test]
async fn review_orders_songs_and_keeps_the_conversation_with_its_selection() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let v = |id: &str| {
        json!({"id":id,"label":"Take","rate":48000,"length":48000,"start":-240,
        "bars":[{"number":1,"at":0,"beats":3},{"number":2,"at":48000}],
        "waveform":[-0.25,0.5],"sections":[{"name":"Intro","at":0,"rgb":[1,2,3]}],
        "source":{"location":"desk","path":V1,"hash":"a".repeat(64),"size":55,"mime":"audio/mpeg"},
        "lossless":{"location":"desk","path":V2,"hash":"b".repeat(64),"size":100,"mime":"audio/wav"}})
    };
    let mut album = json!({"album":"listen","title":"Review","comments":true,
        "songs":[{"id":"b","title":"B","versions":[v("two"),v("one")]},{"id":"a","title":"A","versions":[v("one")]}]});
    album["artwork"] = json!("data:image/png;base64,YWJj");
    let base = "/reviews/band";
    for (key, value) in [("password", json!("short")), ("expires", json!(0))] {
        let mut invalid = album.clone();
        invalid[key] = value;
        assert_eq!(w.app("sam", Method::POST, base, invalid).await.status, 400);
    }
    for bad in [
        json!([v("one"), v("two"), v("three")]),
        json!([v("one"), v("one")]),
        json!([]),
    ] {
        let mut wrong = album.clone();
        wrong["songs"][0]["versions"] = bad;
        assert_eq!(w.app("sam", Method::POST, base, wrong).await.status, 400);
    }
    let malformed = w.app("sam", Method::POST, base, json!({"album":123})).await;
    assert_eq!(malformed.status, 400);
    assert_eq!(malformed.json(), json!({"error":"invalid"}));
    assert_eq!(malformed.headers["cache-control"], "no-store");
    let mut wrong = album.clone();
    wrong["songs"][0]["versions"][0]["source"]["location"] = json!("unknown");
    assert_eq!(w.app("sam", Method::POST, base, wrong).await.status, 400);
    let made = w.app("sam", Method::POST, base, album.clone()).await;
    assert_eq!(made.status, 201, "{}", made.text());
    let id = made.json()["id"].as_str().unwrap().to_owned();
    let member = format!("{base}/{id}");
    let guest = format!("{member}/guest");
    for _ in 0..61 {
        assert_eq!(
            w.app(
                "sam",
                Method::POST,
                &format!("{guest}/session"),
                json!({"secret":"wrong"})
            )
            .await
            .status,
            404
        );
    }
    let root = format!("/studio/api{guest}");
    let app = axum::Router::new().nest("/studio/api", w.app.clone());
    let login = Request::post(format!("{root}/session"))
        .header("content-type", "application/json")
        .header("x-forwarded-proto", "https")
        .body(Body::from(
            json!({"secret":made.json()["secret"]}).to_string(),
        ))
        .unwrap();
    let reply = whole(app.oneshot(login).await.unwrap()).await;
    let set = reply.headers["set-cookie"].to_str().unwrap();
    for part in [
        &format!("Path={root};"),
        "HttpOnly",
        "SameSite=Lax",
        "Secure",
    ] {
        assert!(set.contains(part));
    }
    let cookie = reply.cookie("drive_review").unwrap();
    let h = [("cookie", cookie.as_str())];
    let first_page = w.get_with(&guest, &h).await;
    let validator = first_page.headers["etag"].to_str().unwrap();
    let member_headers = [("authorization", "Bearer sam")];
    let details = w.get_with(&member, &member_headers).await;
    assert_eq!(details.status, 200);
    let owner = [
        member_headers[0],
        ("if-none-match", details.headers["etag"].to_str().unwrap()),
    ];
    assert_eq!(w.get_with(&member, &owner).await.status, 304);
    let page = first_page.json();
    assert_eq!(page["artwork"], album["artwork"]);
    assert_eq!(
        page["songs"][0]["versions"][0]["waveform"],
        json!([-0.25, 0.5])
    );
    w.rooms
        .peek(&drive_files::links::links_doc(SPACE), |d| {
            let Some(loro::ValueOrContainer::Value(loro::LoroValue::String(raw))) =
                d.get_map("reviews").get(&id)
            else {
                panic!("grant missing")
            };
            assert!(!raw.contains("base64") && !raw.contains("-0.25"));
        })
        .await;
    assert_eq!(page["songs"][0]["id"], "b");
    assert_eq!(page["songs"][1]["id"], "a");
    let x = &page["songs"][0]["versions"][0];
    assert_eq!(
        x["lossless"],
        json!({"online":false,"mime":"audio/wav","size":100})
    );
    let bars = album["songs"][0]["versions"][0]["bars"].clone();
    assert_eq!(x["bars"], bars);
    assert_eq!(x["start"], -240);
    assert_eq!(x["sections"][0]["rgb"], json!([1, 2, 3]));
    let note = json!({"song":"b","version":"one","at":100,"by":"Sam","body":"Listen"});
    let notes = format!("{member}/notes");
    let first = w
        .app("sam", Method::POST, &notes, note.clone())
        .await
        .json();
    let mut reply = note.clone();
    reply["parent"] = first["id"].clone();
    assert_eq!(
        w.app("sam", Method::POST, &notes, reply.clone())
            .await
            .status,
        201
    );
    reply["song"] = json!("a");
    assert_eq!(w.app("sam", Method::POST, &notes, reply).await.status, 404);
    let done = format!("{notes}/{}", first["id"].as_str().unwrap());
    assert_eq!(
        w.app("sam", Method::PUT, &done, json!({"done":true}))
            .await
            .status,
        204
    );
    assert_eq!(w.get_with(&member, &owner).await.status, 200);
    let updated = w
        .get_with(&guest, &[h[0], ("if-none-match", validator)])
        .await;
    assert_eq!(updated.status, 200);
    let shown = updated.json();
    assert_eq!(shown["threads"].as_array().unwrap().len(), 2);
    assert!(
        shown["threads"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["done"] == true && t["member"] == true)
    );
    let display = std::fs::read_dir(dir.path().join("review-display"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::remove_file(&display).unwrap();
    for damaged in [false, true] {
        if damaged {
            std::fs::write(&display, b"damaged").unwrap();
        }
        for view in [
            w.get_with(&guest, &h).await,
            w.get_with(&member, &member_headers).await,
        ] {
            assert_eq!(view.status, 200);
            let content = view.json();
            assert!(content["artwork"].is_null());
            assert_eq!(content["songs"][0]["versions"][0]["waveform"], json!([]));
            assert_eq!(content["threads"].as_array().unwrap().len(), 2);
        }
    }
    assert_eq!(
        w.app("sam", Method::PUT, &member, album.clone())
            .await
            .status,
        204
    );
    assert_eq!(
        w.get_with(&guest, &h).await.json()["artwork"],
        album["artwork"]
    );
    album["songs"][0]["versions"] = json!([v("two")]);
    assert_eq!(w.app("sam", Method::PUT, &member, album).await.status, 204);
    assert_eq!(w.get_with(&member, &owner).await.status, 200);
    let updated = w
        .get_with(&guest, &[h[0], ("if-none-match", validator)])
        .await;
    assert_eq!(updated.status, 200);
    let shown = updated.json();
    assert_eq!(shown["threads"], json!([]));
    assert_eq!(shown["expires"], page["expires"]);
    let own = w.app("sam", Method::GET, &member, json!({})).await.json();
    assert_eq!(own["songs"][0]["versions"][0]["bars"], bars);
    assert_eq!(own["threads"].as_array().unwrap().len(), 2);
    assert!(own.get("secret").is_none());
    w.rooms
        .edit(&drive_files::links::links_doc(SPACE), "review", |d| {
            let notes = d.get_map(format!("review-notes-{id}").as_str());
            for i in 2..2000 {
                notes.insert(&i.to_string(), "{}").unwrap();
            }
        })
        .await
        .unwrap();
    let extra = json!({"song":"b","version":"two","at":1,"by":"Sam","body":"More"});
    let full = whole(
        w.open(
            Request::post(format!("{guest}/notes"))
                .header("cookie", &cookie)
                .header("content-type", "application/json")
                .body(Body::from(extra.to_string()))
                .unwrap(),
        )
        .await,
    )
    .await;
    assert_eq!(full.status, 429);
    assert_eq!(full.json(), json!({"error":"full"}));
    assert_eq!(w.app("sam", Method::POST, &notes, extra).await.status, 201);
}

#[tokio::test]
async fn originals_stream_to_members_and_guests() {
    let host = tempfile::tempdir().unwrap();
    let device = tempfile::tempdir().unwrap();
    let w = world(host.path()).await;
    let mut bytes = tone();
    bytes.truncate(128 * 1024);
    w.rooms
        .store
        .put_index(
            SPACE,
            &LocationIndex {
                location: "desk".into(),
                root: String::new(),
                built: 2,
                entries: vec![IndexEntry {
                    path: BASS.into(),
                    dir: false,
                    size: bytes.len() as u64,
                    mtime: 2,
                    sampled: String::new(),
                }],
            },
        )
        .await
        .unwrap();
    let (peer, task, _) = home(&w, device.path(), host.path(), &bytes, true).await;
    let protected = w
        .app(
            "sam",
            Method::GET,
            &format!("/status?space={SPACE}&location=desk"),
            Value::Null,
        )
        .await
        .json();
    assert_eq!(
        protected["protected_location"],
        json!({"id":"desk","device":"sams-tower"})
    );
    w.rooms
        .edit(&drive_files::space_doc(SPACE), "fixture", |d| {
            let mut mirror = space::locations(d)
                .into_iter()
                .find(|l| l.id == "desk")
                .unwrap();
            mirror.mirror_of = "desk".into();
            mirror.id = "mirror".into();
            space::add_location(d, &mirror).unwrap();
        })
        .await
        .unwrap();
    let mirror = w
        .app(
            "sam",
            Method::GET,
            &format!("/status?space={SPACE}&location=mirror"),
            Value::Null,
        )
        .await
        .json();
    assert!(mirror["protected_location"].is_null());
    // This fixture deliberately sends an ordinary Provided answer. The
    // registry alone must be enough to prevent a cache fill.
    let path = BASS.replace(' ', "%20");
    let fetch = format!("/fetch/{SPACE}/desk?path={path}");
    let mirror_fetch = format!("/fetch/{SPACE}/mirror?path={path}");
    let browse = format!("/browse/{SPACE}/sams-tower/file?root=/&path={path}");
    let media = w
        .app(
            "sam",
            Method::POST,
            &format!("/media/sign?space={SPACE}"),
            json!({"location":"desk","path":BASS}),
        )
        .await
        .json();
    let token = w.link_to(BASS, json!({})).await;
    let public = at(&token, &mix(BASS));
    for original in [
        fetch.as_str(),
        mirror_fetch.as_str(),
        browse.as_str(),
        media["url"].as_str().unwrap(),
        public.as_str(),
    ] {
        // A guest follows the link without installing Drive. A member
        // declares support on each request, even on a second range.
        let mut current = original.to_string();
        if original != public {
            for url in [
                original.to_string(),
                format!(
                    "{original}{}cap=old",
                    if original.contains('?') { '&' } else { '?' }
                ),
            ] {
                let denied = w
                    .get_with(
                        &url,
                        &[("authorization", "Bearer sam"), ("range", "bytes=0-0")],
                    )
                    .await;
                assert_eq!(denied.status, 403, "{url}");
                assert!(denied.text().contains("Update Drive"));
            }
            let header = w
                .get_with(
                    original,
                    &[
                        ("authorization", "Bearer sam"),
                        ("drive-capability", "stay-home"),
                        ("range", "bytes=0-0"),
                    ],
                )
                .await;
            assert_eq!(header.status, 206);
            assert_eq!(&header.body[..], &bytes[..1]);
            current.push(if original.contains('?') { '&' } else { '?' });
            current.push_str("cap=stay-home");
        }
        let url = current.as_str();
        let got = w
            .get_with(
                url,
                &[
                    ("authorization", "Bearer sam"),
                    ("range", "bytes=4096-4223"),
                ],
            )
            .await;
        assert_eq!(got.status, 206, "{}", got.text());
        assert_eq!(&got.body[..], &bytes[4096..4224]);
        let got = w.get_with(url, &[("authorization", "Bearer sam")]).await;
        assert_eq!(got.status, 200);
        assert_eq!(&got.body[..], &bytes[..]);
        assert!(
            got.headers["cache-control"]
                .to_str()
                .unwrap()
                .contains("no-store")
        );
    }
    let mut archive = zipped(&w.get(&at(&token, "/zip")).await);
    let mut original = Vec::new();
    archive
        .by_index(0)
        .unwrap()
        .read_to_end(&mut original)
        .unwrap();
    assert_eq!(original, bytes);
    // With no iroh endpoint the older chunk reader must enforce the same
    // rule. Preview requests must be checked before looking in the cache.
    w.rooms
        .edit(&drive_files::space_doc(SPACE), "fixture", |d| {
            space::set_endpoint(d, "sams-tower", "", "").unwrap()
        })
        .await
        .unwrap();
    assert!(
        !w.rooms
            .read(&drive_files::space_doc(SPACE), |d| space::endpoints(d)
                .contains_key("sams-tower"))
            .await
    );
    let preview = format!("/browse/{SPACE}/sams-tower/sidecar/peaks?root=/&path={path}&make=0");
    let key = drive_sidecars::sampled_key(&"a".repeat(64));
    let sidecar = format!("/sidecar/{key}/peaks?space={SPACE}&location=desk&path={path}&make=0");
    for url in [&fetch, &browse, &preview, &sidecar] {
        let denied = w.get_with(url, &[("authorization", "Bearer sam")]).await;
        assert_eq!(denied.status, 403, "{url}");
        assert!(denied.text().contains("Update Drive"), "{url}");
    }
    let base = format!("/browse/{SPACE}/sams-tower");
    for action in ["keep", "index-home"] {
        let denied = w
            .app(
                "sam",
                Method::POST,
                &format!("{base}/{action}"),
                json!({"root":"/","path":"Music","at":"Music","name":"Music"}),
            )
            .await;
        assert!(!denied.status.is_success());
    }
    assert!(w.rooms.fetch(SPACE, "desk", BASS).await.is_err());
    assert!(
        w.rooms
            .make_sidecars(SPACE, "desk", BASS, vec!["text".into()], false)
            .await
            .is_err()
    );
    w.rooms.sync.flush_now().await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    task.abort();
    peer.shutdown().await;
    no_audio(host.path(), &bytes);
}

#[tokio::test]
async fn end_finishes_after_the_phone_disconnects() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let token = w.link_to(MIXES, json!({})).await;
    let url = format!("/links/{SPACE}/{token}");
    let busy = w.rooms.store.hold_writes().await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            w.app("sam", Method::DELETE, &url, Value::Null)
        )
        .await
        .is_err()
    );
    assert!(
        w.rooms
            .endings
            .blocked(super::stream::Kind::File, SPACE, &token)
    );
    drop(busy);
    tokio::time::timeout(Duration::from_secs(5), async {
        while w
            .rooms
            .endings
            .blocked(super::stream::Kind::File, SPACE, &token)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(w.get(&at(&token, "")).await.status, 410);
    let snapshot = w
        .rooms
        .store
        .load(&links_doc(SPACE))
        .await
        .unwrap()
        .unwrap();
    let stored = loro::LoroDoc::new();
    stored.import(&snapshot).unwrap();
    assert!(links::link(&stored, &token).unwrap().revoked > 0);
}

#[tokio::test]
async fn an_ordinary_orphan_mirror_does_not_change_member_caching() {
    let host = tempfile::tempdir().unwrap();
    let device = tempfile::tempdir().unwrap();
    let w = world(host.path()).await;
    let bytes = sound(BASS);
    let (peer, task, hash) = home(&w, device.path(), host.path(), &bytes, false).await;
    w.rooms
        .edit(&drive_files::space_doc(SPACE), "fixture", |d| {
            let mut loc = space::locations(d)
                .into_iter()
                .find(|l| l.id == "desk")
                .unwrap();
            assert!(!space::stays_home(d, "desk"));
            loc.id = "left".into();
            loc.mirror_of = "removed".into();
            space::add_location(d, &loc).unwrap();
        })
        .await
        .unwrap();
    let fetch = format!("/fetch/{SPACE}/desk?path={}", BASS.replace(' ', "%20"));
    let got = w.get_with(&fetch, &[("authorization", "Bearer sam")]).await;
    assert_eq!(got.status, 200);
    assert_eq!(&got.body[..], &bytes[..]);
    let blobs = drive_files::storage::StorageConfig::Fs {
        root: host.path().join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !blobs.has(&hash).await.unwrap() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    task.abort();
    peer.shutdown().await;
}
