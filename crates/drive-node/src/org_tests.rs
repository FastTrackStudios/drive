//! Every route of the node, asked by three people about one org: its own
//! member, a member of another org, and nobody. The other two get nothing
//! and change nothing, however the request is spelled.

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{Method, Request, StatusCode};
use drive_files::index::{IndexEntry, LocationIndex};
use drive_files::{projects, space, tree};
use tower::ServiceExt;

use crate::auth::Principal;

/// A request about org `a`: its route, its address and its body.
struct Ask {
    method: Method,
    route: &'static str,
    url: String,
    body: Vec<u8>,
}

/// Routes that are about no org, or carry their own permission: what they
/// answer has nothing of an org without its token, hash or signature.
const NO_ORG: &[&str] = &[
    "/s/{space}/{token}/unlock",
    "/s/{space}/{token}/data",
    "/s/{space}/{token}/comments/edit",
    "/s/{space}/{token}/comments/delete",
    "/s/{space}/{token}/comments/done",
    "/s/{space}/{token}/review",
    "/s/{space}/{token}/peaks",
    "/s/{space}/{token}/thumb",
    "/s/{space}/{token}/pages",
    "/s/{space}/{token}/page",
    "/reviews/{space}/{id}/guest/session",
    "/reviews/{space}/{id}/guest",
    "/reviews/{space}/{id}/guest/audio/{song}/{version}",
    "/reviews/{space}/{id}/guest/notes",
    "/sync",
    "/health",
    "/sandbox/status",
    "/sandbox/reset",
    "/otlp/v1/traces",
    "/orgs",
    "/media/{hash}",
    "/m/{token}",
    "/s/{space}/{token}",
    "/s/{space}/{token}/file",
    "/s/{space}/{token}/zip",
    "/s/{space}/{token}/ready",
    "/s/{space}/{token}/grant",
    "/s/{space}/{token}/comments",
    "/sites/{space}/{id}",
    "/sites/{space}/{id}/",
    "/sites/{space}/{id}/{*path}",
    "/sidecars/missing",
    "/sidecars/miss",
    "/sidecars/stats",
    "/sidecars/purge",
    "/blobs/{hash}",
    "/pdf/edit/{hash}",
];

/// The part of the names below that no answer to the others may hold.
const SECRET: &str = "nightjar";

fn index(location: &str) -> Vec<u8> {
    drive_files::index::encode(&LocationIndex {
        location: location.into(),
        root: String::new(),
        built: 1,
        entries: vec![IndexEntry {
            path: format!("{SECRET}.wav"),
            dir: false,
            size: 10,
            mtime: 1,
            sampled: "a".repeat(64),
        }],
    })
}

fn asks() -> Vec<Ask> {
    let key = "b".repeat(64);
    let ask = |method, route, url: String, body: Vec<u8>| Ask {
        method,
        route,
        url,
        body,
    };
    let get = |route, url: String| ask(Method::GET, route, url, Vec::new());
    let in_query = |route, more: &str| get(route, format!("{route}?space=a{more}"));
    let json = |v: serde_json::Value| v.to_string().into_bytes();
    let album = json(
        serde_json::json!({"album":"album","title":"Review","comments":true,
        "songs":[{"id":"song","title":"Example","versions":[{"id":"v","label":"Take","rate":48000,"length":48000,"start":0,
        "source":{"location":"desk","path":"mix.wav","hash":"a".repeat(64),"size":55,"mime":"audio/wav"}}]}]}),
    );
    let on_disk = format!("root=%2F&path={SECRET}.wav&name={SECRET}.wav&size=10&mtime=1");
    vec![
        ask(
            Method::PUT,
            "/index/{space}/{location}",
            "/index/a/desk".into(),
            index("desk"),
        ),
        ask(
            Method::DELETE,
            "/index/{space}/{location}",
            "/index/a/gone".into(),
            Vec::new(),
        ),
        ask(
            Method::POST,
            "/reviews/{space}",
            "/reviews/a".into(),
            album.clone(),
        ),
        ask(
            Method::PUT,
            "/reviews/{space}/{id}",
            "/reviews/a/missing".into(),
            album,
        ),
        ask(
            Method::DELETE,
            "/reviews/{space}/{id}",
            "/reviews/a/missing".into(),
            vec![],
        ),
        get("/reviews/{space}", "/reviews/a".into()),
        get("/reviews/{space}/{id}", "/reviews/a/missing".into()),
        ask(
            Method::POST,
            "/reviews/{space}/{id}/notes",
            "/reviews/a/missing/notes".into(),
            json(serde_json::json!({"song":"song","version":"v","at":0,"by":"a","body":"ok"})),
        ),
        ask(
            Method::PUT,
            "/reviews/{space}/{id}/notes/{note}",
            "/reviews/a/missing/notes/n".into(),
            json(serde_json::json!({"done":true})),
        ),
        get("/links/{space}", "/links/a".into()),
        get("/review/{space}/{project}", "/review/a/missing".into()),
        ask(
            Method::DELETE,
            "/links/{space}/{token}",
            "/links/a/missing".into(),
            vec![],
        ),
        ask(
            Method::POST,
            "/links/{space}/{token}/version",
            "/links/a/missing/version".into(),
            json(serde_json::json!({"location":"desk","path":"missing"})),
        ),
        in_query("/search", &format!("&q={SECRET}")),
        ask(
            Method::POST,
            "/search",
            "/search?space=a".into(),
            json(serde_json::json!({ "q": SECRET })),
        ),
        in_query("/list", "&location=desk&path="),
        in_query("/recent", "&location=desk&path="),
        in_query("/tree", ""),
        in_query("/tree/file", &format!("&path={SECRET}.txt")),
        in_query(
            "/copies",
            &format!("&sampled={}&size=10&path={SECRET}.wav", "a".repeat(64)),
        ),
        in_query("/protection", ""),
        in_query("/at-risk", ""),
        in_query("/only-on", &format!("&project={SECRET}")),
        in_query("/stats", ""),
        in_query("/status", ""),
        get("/shared", "/shared?org=a".into()),
        get(
            "/fetch/{space}/{location}",
            format!("/fetch/a/desk?path={SECRET}.wav"),
        ),
        ask(
            Method::POST,
            "/media/sign",
            "/media/sign?space=a".into(),
            json(serde_json::json!({ "location": "desk", "path": format!("{SECRET}.wav") })),
        ),
        get("/orgs/{org}/members", "/orgs/a/members".into()),
        get(
            "/sidecar/{key}/{kind}",
            format!(
                "/sidecar/{key}/peaks?space=a&location=desk&path={SECRET}.wav&name={SECRET}.wav"
            ),
        ),
        ask(
            Method::PUT,
            "/sidecar/{key}/{kind}",
            format!("/sidecar/{key}/peaks?space=a&mime=image/png"),
            b"x".to_vec(),
        ),
        get(
            "/browse/{space}/{device}/roots",
            "/browse/a/pc/roots".into(),
        ),
        get(
            "/browse/{space}/{device}/list",
            "/browse/a/pc/list?root=%2F&path=".into(),
        ),
        get(
            "/browse/{space}/{device}/file",
            format!("/browse/a/pc/file?{on_disk}"),
        ),
        get(
            "/browse/{space}/{device}/sidecar/{kind}",
            format!("/browse/a/pc/sidecar/peaks?{on_disk}"),
        ),
        ask(
            Method::POST,
            "/browse/{space}/{device}/keep",
            "/browse/a/pc/keep".into(),
            json(serde_json::json!({ "root": "/", "path": "x", "at": "x" })),
        ),
        ask(
            Method::POST,
            "/browse/{space}/{device}/index",
            "/browse/a/pc/index".into(),
            json(serde_json::json!({ "root": "/", "path": "x", "name": "x" })),
        ),
        ask(
            Method::POST,
            "/browse/{space}/{device}/index-home",
            "/browse/a/pc/index-home".into(),
            json(serde_json::json!({ "root": "/", "path": "x", "name": "x" })),
        ),
    ]
}

/// The same request with another org said beside the one it is about, in
/// every place and spelling a reader might take it from.
fn spellings(url: &str) -> Vec<String> {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    let mut out = vec![url.to_string()];
    for other in [
        "space=b",
        "org=b",
        "space",
        "org",
        "space=",
        "Space=b",
        "sp%61ce=b",
        "%6frg=b",
        "space=b&space=b",
        "space=b&org=b",
    ] {
        out.push(format!("{path}?{query}&{other}"));
        out.push(format!("{path}?{other}&{query}"));
    }
    out
}

async fn send(app: &Router, token: &str, ask: &Ask, url: &str) -> (StatusCode, Bytes) {
    let mut req = Request::builder()
        .method(ask.method.clone())
        .uri(url)
        .header("content-type", "application/json")
        // Names no reader of the org may believe.
        .header("x-org", "b")
        .header("x-space", "b")
        .header("x-original-url", "/fetch/b/desk")
        .header("x-forwarded-prefix", "/fetch/b");
    if !token.is_empty() {
        req = req.header("authorization", format!("Bearer {token}"));
    }
    let req = req.body(Body::from(ask.body.clone())).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, body)
}

/// A node with orgs `a` and `b`: `ta` and `tb` are signed in, a member of
/// one each. `a` has a computer's folder, a file, a page and a project.
async fn node(dir: &std::path::Path) -> Router {
    let opts = crate::Options {
        issuer: Some("http://127.0.0.1:9".into()),
        no_iroh: true,
        no_backfill: true,
        api_at: vec!["/studio/api".into()],
        ..Default::default()
    };
    let (app, rooms) = crate::build(dir, Vec::new(), opts).await;
    for (token, org) in [("ta", "a"), ("tb", "b")] {
        let p = Principal {
            who: format!("member of {org}"),
            orgs: vec![org.into()],
            all: false,
        };
        rooms.auth.remember(token, p).await;
    }
    for org in ["a", "b"] {
        rooms
            .edit(&drive_files::space_doc(org), "t", |d| {
                let desk = space::Location {
                    id: "desk".into(),
                    name: "Desk".into(),
                    device: "pc".into(),
                    path: "/desk".into(),
                    volume: String::new(),
                    storage: String::new(),
                    mirror_of: String::new(),
                    index: String::new(),
                    files: 0,
                    bytes: 0,
                    built: 0,
                };
                space::add_location(d, &desk).unwrap();
                projects::add_project(d, SECRET, "Project").unwrap();
            })
            .await
            .unwrap();
    }
    let page = Ask {
        method: Method::PUT,
        route: "/blobs/{hash}",
        url: format!("/blobs/{}", drive_files::hash::of_bytes(SECRET.as_bytes())),
        body: SECRET.as_bytes().to_vec(),
    };
    let (status, _) = send(&app, "ta", &page, &page.url).await;
    assert!(status.is_success(), "{status}");
    rooms
        .edit(&drive_files::files_doc("a"), "t", |d| {
            let f = tree::create_file(d, None, &format!("{SECRET}.txt")).unwrap();
            let hash = drive_files::hash::of_bytes(SECRET.as_bytes());
            tree::set_content(d, f, SECRET.len() as u64, &hash).unwrap();
        })
        .await
        .unwrap();
    let put = |location: &str| Ask {
        method: Method::PUT,
        route: "/index/{space}/{location}",
        url: format!("/index/a/{location}"),
        body: index(location),
    };
    for location in ["desk", "gone"] {
        let ask = put(location);
        let (status, _) = send(&app, "ta", &ask, &ask.url).await;
        assert_eq!(status, StatusCode::OK);
    }
    app
}

/// What the org's own member finds in the two folders.
async fn found(app: &Router) -> (Bytes, Bytes) {
    let list = |location: &str| Ask {
        method: Method::GET,
        route: "/list",
        url: format!("/list?space=a&location={location}&path="),
        body: Vec::new(),
    };
    let (desk, gone) = (list("desk"), list("gone"));
    let (s, desk) = send(app, "ta", &desk, &desk.url).await;
    assert_eq!(s, StatusCode::OK);
    let (s, gone) = send(app, "ta", &gone, &gone.url).await;
    assert_eq!(s, StatusCode::OK);
    (desk, gone)
}

fn says_it(body: &Bytes) -> bool {
    String::from_utf8_lossy(body).contains(SECRET)
}

#[tokio::test]
async fn every_route_is_in_one_of_the_two_lists() {
    let dir = tempfile::tempdir().unwrap();
    let app = node(dir.path()).await;
    // A router's own account of itself names each route once.
    let account = format!("{app:?}");
    let routes: Vec<&str> = account
        .split('"')
        .filter(|s| s.len() > 1 && s.starts_with('/') && !s.contains("__private"))
        .collect();
    assert!(routes.len() > 40, "{routes:?}");
    let asked: Vec<&str> = asks().iter().map(|a| a.route).collect();
    for route in &routes {
        let own = route.strip_prefix("/studio/api").unwrap_or(route);
        assert!(
            asked.contains(&own) || NO_ORG.contains(&own),
            "{route}: whose is it? Say so here"
        );
    }
    for route in asked.iter().chain(NO_ORG) {
        assert!(routes.contains(route), "{route} is no route any more");
    }
}

#[tokio::test]
async fn an_org_is_its_members_on_every_route() {
    let dir = tempfile::tempdir().unwrap();
    let app = node(dir.path()).await;
    let before = found(&app).await;
    assert!(says_it(&before.0) && says_it(&before.1));
    for ask in asks() {
        for prefix in ["", "/studio/api"] {
            for url in spellings(&ask.url) {
                let url = format!("{prefix}{url}");
                for (token, plain) in [
                    ("tb", StatusCode::FORBIDDEN),
                    ("", StatusCode::UNAUTHORIZED),
                ] {
                    let (status, body) = send(&app, token, &ask, &url).await;
                    let refused = [plain, StatusCode::BAD_REQUEST].contains(&status);
                    assert!(refused, "{} {url} as {token:?}: {status}", ask.method);
                    assert!(!says_it(&body), "{} {url} as {token:?}", ask.method);
                }
            }
            let (status, _) = send(&app, "tb", &ask, &format!("{prefix}{}", ask.url)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{} {}", ask.method, ask.url);
        }
    }
    assert_eq!(found(&app).await, before, "nothing was written or dropped");

    // Its own member is answered, on the same addresses.
    let closed = [
        StatusCode::BAD_REQUEST,
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
    ];
    for ask in asks() {
        let (status, body) = send(&app, "ta", &ask, &ask.url).await;
        assert!(
            !closed.contains(&status),
            "{} {}: {status}",
            ask.method,
            ask.url
        );
        if ["/search", "/list", "/recent", "/tree", "/tree/file"].contains(&ask.route) {
            assert_eq!(status, StatusCode::OK, "{}", ask.url);
            assert!(says_it(&body), "{} answers with its own files", ask.url);
        }
    }
    let after = found(&app).await;
    assert!(says_it(&after.0) && !says_it(&after.1));
}
