//! Parts in another org's locations, and who may read them (drive#52):
//! through the node's own guards, signed in with tokens the (unreached)
//! issuer is taken to have answered for.

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::routing::get;
use drive_files::projects::{self, Lend};
use drive_files::space::{self, Location};
use tower::ServiceExt;

use crate::auth::{Auth, Principal};
use crate::rooms::Rooms;

struct World {
    rooms: Arc<Rooms>,
    app: Router,
    project: String,
    part: String,
}

fn location(id: &str, device: &str, path: &str) -> Location {
    Location {
        id: id.into(),
        name: id.into(),
        device: device.into(),
        path: path.into(),
        volume: String::new(),
        storage: String::new(),
        mirror_of: String::new(),
        index: String::new(),
        files: 0,
        bytes: 0,
        built: 0,
    }
}

/// A church's song shared with a band; its stems on a member's own
/// computer, in their personal org `cody`, which lends the folder.
async fn world(dir: &std::path::Path) -> World {
    let store = crate::store::Store::open(&dir.join("drive.db"))
        .await
        .unwrap();
    let rooms = Arc::new(Rooms::new(
        store,
        Auth::new(Some("http://127.0.0.1:9".into())),
    ));
    for (token, who, orgs) in [
        ("tb", "band member", vec!["band"]),
        ("tc", "church member", vec!["church"]),
        ("tm", "cody", vec!["cody", "church"]),
        ("ts", "stranger", vec!["elsewhere"]),
    ] {
        let p = Principal {
            who: who.into(),
            orgs: orgs.into_iter().map(str::to_string).collect(),
            all: false,
        };
        rooms.auth.remember(token, p).await;
    }
    let (project, part) = rooms
        .edit("church/drive:space", "t", |d| {
            space::add_location(d, &location("church-pc", "pc", "/srv/church")).unwrap();
            let p = projects::add_project(d, "Amazing Grace", "MusicRecording").unwrap();
            let x =
                projects::add_part_in(d, &p, "Stems", "cody", "laptop-music", "AG/Stems").unwrap();
            projects::add_part(d, &p, "Charts", "church-pc", "Charts").unwrap();
            projects::share_with_org(d, &p, "band", true).unwrap();
            (p, x)
        })
        .await
        .unwrap();
    rooms
        .edit("cody/drive:space", "t", |d| {
            space::add_location(d, &location("laptop-music", "dev1", "/home/c/Music")).unwrap();
            space::add_location(d, &location("private", "dev1", "/home/c/Private")).unwrap();
            projects::lend(
                d,
                &Lend {
                    org: "church".into(),
                    project: project.clone(),
                    part: part.clone(),
                    location: "laptop-music".into(),
                    path: "AG/Stems".into(),
                },
            )
            .unwrap();
        })
        .await
        .unwrap();
    let ok = || async { "ok" };
    let app = Router::new()
        .merge(
            Router::new()
                .route("/list", get(ok))
                .route("/recent", get(ok))
                .route("/search", get(ok).post(ok))
                .route("/fetch/{space}/{location}", get(ok))
                .layer(axum::middleware::from_fn_with_state(
                    rooms.clone(),
                    crate::guard,
                )),
        )
        .merge(Router::new().route("/sidecar/{key}/{kind}", get(ok)).layer(
            axum::middleware::from_fn_with_state(rooms.clone(), crate::guard_sidecars),
        ))
        .merge(
            Router::new()
                .route("/browse/{space}/{device}/file", get(ok))
                .route("/browse/{space}/{device}/list", get(ok))
                .layer(axum::middleware::from_fn_with_state(
                    rooms.clone(),
                    crate::browse::guard,
                )),
        );
    World {
        rooms,
        app,
        project,
        part,
    }
}

async fn status(app: &Router, token: &str, url: &str) -> StatusCode {
    let req = axum::http::Request::get(url)
        .header("authorization", format!("Bearer {token}"))
        .body(axum::body::Body::empty())
        .unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

const STEM: &str = "/fetch/cody/laptop-music?path=AG/Stems/kick.wav";

#[tokio::test]
async fn the_shared_projects_people_read_exactly_its_parts() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let allowed = [
        // The band (the project is shared with it): the lent stems…
        ("tb", "/list?space=cody&location=laptop-music&path=AG/Stems"),
        (
            "tb",
            "/list?space=cody&location=laptop-music&path=AG%2FStems%2FTake%202",
        ),
        ("tb", STEM),
        (
            "tb",
            "/sidecar/abc/waveform?space=cody&location=laptop-music&path=AG/Stems/kick.wav",
        ),
        (
            "tb",
            "/browse/cody/dev1/file?root=/home/c&path=Music/AG/Stems/kick.wav",
        ),
        // …and the church's own part.
        ("tb", "/fetch/church/church-pc?path=Charts/a.pdf"),
        // The church's members (the project's org), not in cody.
        ("tc", STEM),
        // Cody: everything of their own org.
        ("tm", "/fetch/cody/private?path=diary.txt"),
        ("tm", "/search?space=cody"),
    ];
    for (t, url) in allowed {
        assert_eq!(status(&w.app, t, url).await, StatusCode::OK, "{t} {url}");
    }
}

#[tokio::test]
async fn nothing_else_of_either_org() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let denied = [
        // Above the part, beside it, out of it, another location.
        ("tb", "/list?space=cody&location=laptop-music&path=AG"),
        ("tb", "/list?space=cody&location=laptop-music"),
        // Named again, with nothing in it: the handler would answer that.
        (
            "tb",
            "/list?space=cody&location=laptop-music&path=AG/Stems&path",
        ),
        (
            "tb",
            "/list?space=cody&location=laptop-music&path=AG/Stems&path=",
        ),
        ("tb", "/fetch/cody/laptop-music?path=AG/Stems2/x.wav"),
        ("tb", "/fetch/cody/laptop-music?path=AG/Stems/../../secret"),
        ("tb", "/fetch/cody/private?path=diary.txt"),
        ("tb", "/fetch/church/church-pc?path=Finance/budget.xlsx"),
        // Never the orgs' searches.
        ("tb", "/search?space=cody"),
        ("tb", "/search?space=church"),
        ("tc", "/search?space=cody"),
        // A device's disks: one file of the part, never a listing.
        (
            "tb",
            "/browse/cody/dev1/list?root=/home/c&path=Music/AG/Stems",
        ),
        (
            "tb",
            "/browse/cody/dev1/file?root=/home/c&path=Music/AG/Other.wav",
        ),
        (
            "tb",
            "/browse/cody/dev1/file?root=/home/c&path=Music/AG/Stems/../../Private/diary.txt",
        ),
        (
            "tb",
            "/sidecar/abc/waveform?space=cody&location=private&path=diary.txt",
        ),
        // Someone in none of the orgs: nothing.
        ("ts", STEM),
        ("ts", "/fetch/church/church-pc?path=Charts/a.pdf"),
        (
            "ts",
            "/browse/cody/dev1/file?root=/home/c&path=Music/AG/Stems/kick.wav",
        ),
    ];
    for (t, url) in denied {
        assert_eq!(
            status(&w.app, t, url).await,
            StatusCode::FORBIDDEN,
            "{t} {url}"
        );
    }
}

#[tokio::test]
async fn the_newest_files_are_the_orgs_members_alone() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let private = "/recent?space=cody&location=private&path=";
    // The part the band may list, asked for its newest files.
    let part = "/recent?space=cody&location=laptop-music&path=AG/Stems";
    for url in [private, part] {
        assert_eq!(status(&w.app, "tm", url).await, StatusCode::OK, "{url}");
        for t in ["tb", "tc", "ts"] {
            let got = status(&w.app, t, url).await;
            assert_eq!(got, StatusCode::FORBIDDEN, "{t} {url}");
        }
        // Nobody: not signed in, or with a token the issuer does not know.
        let got = status(&w.app, "nobody", url).await;
        assert_eq!(got, StatusCode::UNAUTHORIZED, "{url}");
    }
}

#[tokio::test]
async fn a_part_without_its_lend_is_not_readable() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    // A church member points a part at another folder of cody's: cody
    // never lent it.
    let (p, x) = (w.project.clone(), w.part.clone());
    w.rooms
        .edit("church/drive:space", "t", |d| {
            projects::add_part_in(d, &p, "Diary", "cody", "private", "").unwrap();
        })
        .await
        .unwrap();
    assert_eq!(
        status(&w.app, "tb", "/fetch/cody/private?path=diary.txt").await,
        StatusCode::FORBIDDEN
    );
    // Cody takes the stems back: the band loses them, the lend's own
    // members keep them.
    w.rooms
        .edit("cody/drive:space", "t", |d| {
            projects::unlend(d, "church", &p, &x).unwrap();
        })
        .await
        .unwrap();
    assert_eq!(status(&w.app, "tb", STEM).await, StatusCode::FORBIDDEN);
    assert_eq!(status(&w.app, "tc", STEM).await, StatusCode::FORBIDDEN);
    assert_eq!(status(&w.app, "tm", STEM).await, StatusCode::OK);
}

#[tokio::test]
async fn only_an_orgs_members_change_its_registry() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let band = w.rooms.auth.principal(Some("tb"), false).await.unwrap();
    let church = w.rooms.auth.principal(Some("tc"), false).await.unwrap();
    // The band sees the church's registry (its shared project) but cannot
    // rewrite it, nor cody's (where the lends are).
    assert!(w.rooms.may(&band, "church/drive:space").await);
    assert!(!w.rooms.may_write(&band, "church/drive:space").await);
    assert!(!w.rooms.may_write(&band, "cody/drive:space").await);
    assert!(w.rooms.may_write(&church, "church/drive:space").await);
    assert!(!w.rooms.may_write(&church, "cody/drive:space").await);
}

#[tokio::test]
async fn a_share_link_offers_a_lent_part_and_only_while_it_is_lent() {
    use drive_files::index::{IndexEntry, LocationIndex};
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let file = |path: &str| IndexEntry {
        path: path.into(),
        dir: false,
        size: 10,
        mtime: 1,
        sampled: String::new(),
    };
    for (space, loc, files) in [
        (
            "cody",
            "laptop-music",
            vec!["AG/Stems/kick.wav", "AG/Other.wav"],
        ),
        ("church", "church-pc", vec!["Charts/a.pdf"]),
    ] {
        let index = LocationIndex {
            location: loc.into(),
            root: String::new(),
            built: 1,
            entries: files.into_iter().map(file).collect(),
        };
        w.rooms.store.put_index(space, &index).await.unwrap();
    }
    let token = "0b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f";
    let p = w.project.clone();
    w.rooms
        .edit("church/drive:space", "t", |d| {
            projects::add_share(d, token, &p, &[], "t").unwrap();
        })
        .await
        .unwrap();
    let blobs = drive_files::storage::StorageConfig::Fs {
        root: dir.path().join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    let catalog = crate::catalog::Catalog {
        rooms: w.rooms.clone(),
        blobs,
        names: Default::default(),
        reports: Default::default(),
    };
    let app = Router::new()
        .route("/s/{space}/{token}", get(crate::share::page))
        .with_state(catalog);
    let page = |app: Router| async move {
        let req = axum::http::Request::get(format!("/s/church/{token}"))
            .body(axum::body::Body::empty())
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        let body = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        String::from_utf8_lossy(&body).into_owned()
    };
    let html = page(app.clone()).await;
    assert!(html.contains("kick.wav"), "the lent stems are offered");
    assert!(html.contains("a.pdf"), "and the church's own charts");
    assert!(!html.contains("Other.wav"), "nothing beside the part");

    let x = w.part.clone();
    w.rooms
        .edit("cody/drive:space", "t", |d| {
            projects::unlend(d, "church", &p, &x).unwrap();
        })
        .await
        .unwrap();
    let html = page(app).await;
    assert!(!html.contains("kick.wav"), "taken back: no longer offered");
    assert!(html.contains("a.pdf"));
}

#[tokio::test]
async fn duplicate_or_mismatched_org_query_params_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let bad = [
        ("tb", "/list?space=band&space=cody&location=private"),
        ("tb", "/search?space=band&space=church&q=a"),
        ("tb", "/list?org=band&space=cody&location=private"),
        ("tb", "/search?org=band&q=a"),
        ("tb", "/list?location=private"),
        ("tb", "/recent?location=private"),
        ("tb", "/recent?space=band&space=cody&location=private"),
        ("tb", "/recent?org=band&space=cody&location=private"),
        (
            "tb",
            "/sidecar/abc/waveform?org=band&location=private&path=diary.txt",
        ),
        // One org in the path, their own in the query.
        ("tb", "/fetch/cody/private?path=diary.txt&space=band"),
        ("tb", "/fetch/cody/private?path=diary.txt&org=band"),
    ];
    for (t, url) in bad {
        assert_eq!(
            status(&w.app, t, url).await,
            StatusCode::BAD_REQUEST,
            "{t} {url}"
        );
    }
}

#[tokio::test]
async fn share_link_permissions_and_guest_name_dedup() {
    use drive_files::index::{IndexEntry, LocationIndex};
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    w.rooms
        .store
        .put_index(
            "church",
            &LocationIndex {
                location: "church-pc".into(),
                root: String::new(),
                built: 1,
                entries: vec![IndexEntry {
                    path: "Charts/mix.wav".into(),
                    dir: false,
                    size: 42,
                    mtime: 1,
                    sampled: String::new(),
                }],
            },
        )
        .await
        .unwrap();

    let comment_tok = "1b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f";
    let view_tok = "2b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f";
    let p = w.project.clone();
    let charts_part = w
        .rooms
        .read("church/drive:space", |d| {
            projects::projects(d)
                .into_iter()
                .find(|pr| pr.id == p)
                .unwrap()
                .parts
                .into_iter()
                .find(|x| x.location == "church-pc")
                .unwrap()
                .id
        })
        .await;
    w.rooms
        .edit("church/drive:space", "t", |d| {
            projects::add_share_with(
                d,
                "3b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f",
                &p,
                &[],
                "t",
                false,
                true,
            )
            .unwrap();
            projects::add_share_with(d, comment_tok, &p, &[], "t", false, true).unwrap();
            projects::add_share_with(d, view_tok, &p, &[], "t", false, false).unwrap();
        })
        .await
        .unwrap();

    let blobs = drive_files::storage::StorageConfig::Fs {
        root: dir.path().join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    let catalog = crate::catalog::Catalog {
        rooms: w.rooms.clone(),
        blobs,
        names: Default::default(),
        reports: Default::default(),
    };
    let app = Router::new()
        .route("/s/{space}/{token}", get(crate::share::page))
        .route("/s/{space}/{token}/file", get(crate::share::file))
        .route("/s/{space}/{token}/zip", get(crate::share::zip))
        .route(
            "/s/{space}/{token}/comments",
            get(crate::share::comments).post(crate::share::comment),
        )
        .with_state(catalog);

    // Comment-only link: no zip button, comment form shown even when computer is off.
    let res = app
        .clone()
        .oneshot(
            axum::http::Request::get(format!("/s/church/{comment_tok}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = String::from_utf8_lossy(
        &axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .into_owned();
    assert!(
        !html.contains("/zip"),
        "no zip download on comment-only share"
    );
    assert!(html.contains("<form>"), "comment form rendered");

    // Zip and non-inline file download are forbidden.
    let res = app
        .clone()
        .oneshot(
            axum::http::Request::get(format!("/s/church/{comment_tok}/zip"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    let res = app
        .clone()
        .oneshot(
            axum::http::Request::get(format!(
                "/s/church/{comment_tok}/file?part={charts_part}&path=Charts/mix.wav"
            ))
            .body(axum::body::Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // Posting a comment as "Alice (guest)" strips trailing "(guest)" so it is not duplicated.
    let post_body = serde_json::json!({
        "part": charts_part,
        "path": "Charts/mix.wav",
        "name": "Alice (guest)",
        "body": "Love the chorus"
    })
    .to_string();
    let res = app
        .clone()
        .oneshot(
            axum::http::Request::post(format!("/s/church/{comment_tok}/comments"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(post_body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app
        .clone()
        .oneshot(
            axum::http::Request::get(format!(
                "/s/church/{comment_tok}/comments?part={charts_part}&path=Charts/mix.wav"
            ))
            .body(axum::body::Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let list: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(list["threads"][0]["by"], "Alice (guest)");

    let res = app
        .clone()
        .oneshot(
            axum::http::Request::get(format!(
                "/s/church/3b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f/comments?part={charts_part}&path=Charts/mix.wav"
            ))
            .body(axum::body::Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let other: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(other["threads"], serde_json::json!([]));

    // View-only link (neither download nor comments): hides form and refuses comments API.
    let res = app
        .clone()
        .oneshot(
            axum::http::Request::get(format!("/s/church/{view_tok}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = String::from_utf8_lossy(
        &axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .into_owned();
    assert!(!html.contains("/zip"));
    assert!(!html.contains("<form>"));

    let res = app
        .oneshot(
            axum::http::Request::get(format!(
                "/s/church/{view_tok}/comments?part={charts_part}&path=Charts/mix.wav"
            ))
            .body(axum::body::Body::empty())
            .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_posted_search_is_guarded_as_the_get() {
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let post = |token: &'static str, url: &'static str| {
        let app = w.app.clone();
        async move {
            let req = axum::http::Request::post(url)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(axum::body::Body::from(r#"{"sampled":[]}"#))
                .unwrap();
            app.oneshot(req).await.unwrap().status()
        }
    };
    assert_eq!(post("tm", "/search?space=cody").await, StatusCode::OK);
    assert_eq!(
        post("tb", "/search?space=cody").await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(post("tm", "/search").await, StatusCode::BAD_REQUEST);
}

/// "Download all" (drive#287): its `Content-Length` is the bytes sent, the
/// zip opens with its CRCs right, a file whose computer is off is named in
/// MISSING.txt, and a file that fails as it is read cuts the body off with
/// an error instead of ending as a finished-looking zip.
#[tokio::test]
async fn download_all_says_its_length_and_fails_rather_than_ends_short() {
    use std::io::Read;

    use drive_files::index::{IndexEntry, LocationIndex};
    use drive_files::projects::Available;
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let blobs = drive_files::storage::StorageConfig::Fs {
        root: dir.path().join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .unwrap();
    // Several of the node's 4 MiB pieces.
    let big: Vec<u8> = (0..(9u32 << 20) + 5).map(|i| (i % 251) as u8).collect();
    let hash = blobs.put(big.clone()).await.unwrap();
    let entry = |path: &str, size: usize| IndexEntry {
        path: path.into(),
        dir: false,
        size: size as u64,
        mtime: 1,
        sampled: String::new(),
    };
    w.rooms
        .store
        .put_index(
            "church",
            &LocationIndex {
                location: "church-pc".into(),
                root: String::new(),
                built: 1,
                entries: vec![
                    entry("Charts/mix.wav", big.len()),
                    entry("Charts/off.pdf", 7),
                ],
            },
        )
        .await
        .unwrap();
    let token = "3b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f";
    let p = w.project.clone();
    let size = big.len() as i64;
    let h = hash.clone();
    w.rooms
        .edit("church/drive:space", "t", |d| {
            projects::add_share(d, token, &p, &[], "t").unwrap();
            let a = Available {
                hash: h,
                size,
                mtime: 1,
            };
            projects::set_available(d, "church-pc", "Charts/mix.wav", Some(&a)).unwrap();
        })
        .await
        .unwrap();
    let catalog = crate::catalog::Catalog {
        rooms: w.rooms.clone(),
        blobs,
        names: Default::default(),
        reports: Default::default(),
    };
    let app = Router::new()
        .route("/s/{space}/{token}/zip", get(crate::share::zip))
        .with_state(catalog);
    let get_zip = || async {
        let res = app
            .clone()
            .oneshot(
                axum::http::Request::get(format!("/s/church/{token}/zip"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let len: u64 = res.headers()["content-length"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        (len, axum::body::to_bytes(res.into_body(), 64 << 20).await)
    };

    assert_eq!(w.rooms.store.zip_crc(&hash).await.unwrap(), None);
    let (len, body) = get_zip().await;
    let body = body.expect("the zip ends well");
    assert_eq!(len, body.len() as u64, "Content-Length is what was sent");
    let mut a = zip::ZipArchive::new(std::io::Cursor::new(body.to_vec())).unwrap();
    assert_eq!(a.len(), 2);
    let mut got = Vec::new();
    a.by_name("Charts/mix.wav")
        .unwrap()
        .read_to_end(&mut got)
        .unwrap();
    assert!(got == big, "the kept file, whole");
    let crc = crc32fast::hash(&big);
    assert_eq!(w.rooms.store.zip_crc(&hash).await.unwrap(), Some(crc));
    let mut note = String::new();
    a.by_name("MISSING.txt")
        .unwrap()
        .read_to_string(&mut note)
        .unwrap();
    assert!(note.contains("Charts/off.pdf"), "{note}");

    // The kept file goes bad on disk (same size): its last piece no longer
    // checks out, and the body breaks off.
    let on_disk = dir.path().join("blobs").join(drive_files::blob::key(&hash));
    let mut bad = big.clone();
    bad[5] ^= 0xff;
    std::fs::write(&on_disk, &bad).unwrap();
    let (_, body) = get_zip().await;
    assert!(body.is_err(), "a file that fails cuts the download off");
    assert_eq!(w.rooms.store.zip_crc(&hash).await.unwrap(), Some(crc));
}

/// A link's grant (docs/web.md): its level, person and files, for the
/// app the link opens; past its expiry it is gone.
#[tokio::test]
async fn a_share_links_grant_says_its_level_person_and_files_until_it_expires() {
    use drive_files::index::{IndexEntry, LocationIndex};
    use drive_files::projects::{Grant, Level};
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let index = LocationIndex {
        location: "church-pc".into(),
        root: String::new(),
        built: 1,
        entries: ["Charts/a.pdf", "Charts/b.pdf"]
            .into_iter()
            .map(|p| IndexEntry {
                path: p.into(),
                dir: false,
                size: 10,
                mtime: 1,
                sampled: String::new(),
            })
            .collect(),
    };
    w.rooms.store.put_index("church", &index).await.unwrap();
    let (player, gone) = (
        "0b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f",
        "1b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f",
    );
    let p = w.project.clone();
    w.rooms
        .edit("church/drive:space", "t", |d| {
            let g = Grant {
                level: Level::View,
                person: "Bass".into(),
                expires: 0,
                download: false,
            };
            projects::add_share_grant(d, player, &p, &[], "t", &g).unwrap();
            let old = Grant { expires: 1, ..g };
            projects::add_share_grant(d, gone, &p, &[], "t", &old).unwrap();
        })
        .await
        .unwrap();
    let catalog = crate::catalog::Catalog {
        rooms: w.rooms.clone(),
        blobs: drive_files::storage::StorageConfig::Memory.blobs().unwrap(),
        names: Default::default(),
        reports: Default::default(),
    };
    let app = Router::new()
        .route("/s/{space}/{token}/grant", get(crate::share::grant))
        .route("/s/{space}/{token}", get(crate::share::page))
        .with_state(catalog);
    let ask = |url: String| {
        let app = app.clone();
        async move {
            let req = axum::http::Request::get(url)
                .body(axum::body::Body::empty())
                .unwrap();
            let res = app.oneshot(req).await.unwrap();
            let status = res.status();
            let body = axum::body::to_bytes(res.into_body(), 1 << 20)
                .await
                .unwrap();
            (status, body)
        }
    };
    let (s, body) = ask(format!("/s/church/{player}/grant")).await;
    assert_eq!(s, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["level"], "view");
    assert_eq!(v["person"], "Bass");
    assert_eq!(v["comments"], false);
    assert_eq!(v["meets"], true, "an app may offer to work on it together");
    let names: Vec<&str> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"a.pdf") && names.contains(&"b.pdf"), "{v}");

    // Expired: the same 404 as a link that never was, page and grant alike.
    assert_eq!(
        ask(format!("/s/church/{gone}/grant")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        ask(format!("/s/church/{gone}")).await.0,
        StatusCode::NOT_FOUND
    );
}

/// A project whose parts are in the org's Drive tree (what FastTrackStudio
/// sends a setlist as): a song's folder and the setlist file. The link's
/// grant lists exactly their files by tree path, `/file` gives their bytes
/// from the node's blobs, the zip holds them, and nothing else of the tree
/// can be had through the link.
#[tokio::test]
async fn a_share_link_opens_drive_tree_parts() {
    use std::io::Read;

    use drive_files::projects::{Grant, Level, TREE};
    use drive_files::tree;
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let blobs = drive_files::storage::StorageConfig::Memory.blobs().unwrap();
    let replacement_store = blobs.clone();
    let setlist = b"sunday setlist".to_vec();
    let chart = b"know me chart".to_vec();
    let secret = b"not shared".to_vec();
    let (h_set, h_chart, h_secret) = (
        blobs.put(setlist.clone()).await.unwrap(),
        blobs.put(chart.clone()).await.unwrap(),
        blobs.put(secret.clone()).await.unwrap(),
    );
    w.rooms
        .edit("church/drive:files", "t", |d| {
            let file = |parent, name: &str, bytes: &[u8], hash: &str| {
                let f = tree::create_file(d, Some(parent), name).unwrap();
                tree::set_content(d, f, bytes.len() as u64, hash).unwrap();
            };
            let studio = tree::mkdir(d, None, "Studio").unwrap();
            let songs = tree::mkdir(d, Some(studio), "Songs").unwrap();
            let song = tree::mkdir(d, Some(songs), "Know Me").unwrap();
            file(song, "Know Me.song", &chart, &h_chart);
            let sets = tree::mkdir(d, Some(studio), "Setlists").unwrap();
            file(sets, "sunday.setlist", &setlist, &h_set);
            file(sets, "other.setlist", &secret, &h_secret);
            file(songs, "Secret.song", &secret, &h_secret);
        })
        .await
        .unwrap();
    let token = "4b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f";
    let (songs_part, set_part) = w
        .rooms
        .edit("church/drive:space", "t", |d| {
            let p = projects::add_project(d, "Sunday", "Setlist").unwrap();
            let songs = projects::add_part(d, &p, "Know Me", TREE, "Studio/Songs/Know Me").unwrap();
            let set = projects::add_part(d, &p, "Setlist", TREE, "Studio/Setlists/sunday.setlist")
                .unwrap();
            let g = Grant {
                level: Level::Edit,
                person: String::new(),
                expires: 0,
                download: true,
            };
            projects::add_share_grant(d, token, &p, &[], "t", &g).unwrap();
            (songs, set)
        })
        .await
        .unwrap();
    let catalog = crate::catalog::Catalog {
        rooms: w.rooms.clone(),
        blobs,
        names: Default::default(),
        reports: Default::default(),
    };
    let app = Router::new()
        .route("/s/{space}/{token}/grant", get(crate::share::grant))
        .route("/s/{space}/{token}/file", get(crate::share::file))
        .route("/s/{space}/{token}/zip", get(crate::share::zip))
        .with_state(catalog);
    let ask = |url: String| {
        let app = app.clone();
        async move {
            let req = axum::http::Request::get(url)
                .body(axum::body::Body::empty())
                .unwrap();
            let res = app.oneshot(req).await.unwrap();
            let status = res.status();
            let body = axum::body::to_bytes(res.into_body(), 1 << 20)
                .await
                .unwrap();
            (status, body)
        }
    };

    let (s, body) = ask(format!("/s/church/{token}/grant")).await;
    assert_eq!(s, StatusCode::OK);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let mut files: Vec<(String, String, u64)> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["part"].as_str().unwrap().to_string(),
                f["path"].as_str().unwrap().to_string(),
                f["size"].as_u64().unwrap(),
            )
        })
        .collect();
    files.sort();
    let mut want = vec![
        (
            songs_part.clone(),
            "Studio/Songs/Know Me/Know Me.song".to_string(),
            chart.len() as u64,
        ),
        (
            set_part.clone(),
            "Studio/Setlists/sunday.setlist".to_string(),
            setlist.len() as u64,
        ),
    ];
    want.sort();
    assert_eq!(files, want, "{v}");

    let file = |part: &str, path: &str| {
        format!(
            "/s/church/{token}/file?part={part}&path={}",
            path.replace(' ', "%20")
        )
    };
    let (s, body) = ask(file(&set_part, "Studio/Setlists/sunday.setlist")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body.as_ref(), setlist.as_slice());
    let (s, body) = ask(file(&songs_part, "Studio/Songs/Know Me/Know Me.song")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body.as_ref(), chart.as_slice());

    let zip_url = format!("/s/church/{token}/zip");
    // Before a first download there is no CRC for the skipped files.
    let suffix = axum::http::Request::get(&zip_url)
        .header("range", "bytes=-10")
        .body(axum::body::Body::empty())
        .unwrap();
    let cold = app.clone().oneshot(suffix).await.unwrap();
    assert_eq!(cold.status(), StatusCode::OK);
    let original_tag = cold.headers()["etag"].clone();
    let whole_zip = axum::body::to_bytes(cold.into_body(), 1 << 20)
        .await
        .unwrap();
    let file_url = file(&set_part, "Studio/Setlists/sunday.setlist");
    for (url, whole) in [
        (file_url, setlist.as_slice()),
        (zip_url, whole_zip.as_ref()),
    ] {
        let fetch = |range: String, tag: Option<String>| {
            let mut req = axum::http::Request::get(&url).header("range", range);
            if let Some(tag) = tag {
                req = req.header("if-range", tag);
            }
            app.clone()
                .oneshot(req.body(axum::body::Body::empty()).unwrap())
        };
        let mid = whole.len() / 2;
        let first = fetch(format!("bytes=0-{}", mid - 1), None).await.unwrap();
        assert_eq!(first.status(), StatusCode::PARTIAL_CONTENT);
        let tag = first.headers()["etag"].to_str().unwrap().to_string();
        assert_eq!(first.headers()["content-length"], mid.to_string());
        let first = axum::body::to_bytes(first.into_body(), 1 << 20)
            .await
            .unwrap();
        let rest = fetch(format!("bytes={mid}-"), Some(tag.clone()))
            .await
            .unwrap();
        assert_eq!(rest.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(rest.headers()["etag"], tag);
        let rest = axum::body::to_bytes(rest.into_body(), 1 << 20)
            .await
            .unwrap();
        assert_eq!([first.as_ref(), rest.as_ref()].concat(), whole);
        for stale in ["\"other\"".to_string(), format!("W/{tag}")] {
            let full = fetch("bytes=2-".into(), Some(stale)).await.unwrap();
            assert_eq!(full.status(), StatusCode::OK);
            assert_eq!(
                axum::body::to_bytes(full.into_body(), 1 << 20)
                    .await
                    .unwrap()
                    .as_ref(),
                whole
            );
        }
        let beyond = fetch(format!("bytes={}-", whole.len()), None)
            .await
            .unwrap();
        assert_eq!(beyond.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    }

    // Outside the parts, by name or by `..`, or under the wrong part.
    for (part, path) in [
        (&set_part, "Studio/Setlists/other.setlist"),
        (&songs_part, "Studio/Songs/Secret.song"),
        (&songs_part, "Studio/Songs/Know Me/../Secret.song"),
        (&set_part, "Studio/Setlists/sunday.setlist/../other.setlist"),
        (&songs_part, "Studio/Setlists/sunday.setlist"),
    ] {
        assert_eq!(
            ask(file(part, path)).await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }

    let (s, body) = ask(format!("/s/church/{token}/zip")).await;
    assert_eq!(s, StatusCode::OK);
    let mut a = zip::ZipArchive::new(std::io::Cursor::new(body.to_vec())).unwrap();
    let mut names: Vec<String> = a.file_names().map(str::to_string).collect();
    names.sort();
    assert_eq!(names, ["Know Me/Know Me.song", "Setlist/sunday.setlist"]);
    let mut got = Vec::new();
    a.by_name("Setlist/sunday.setlist")
        .unwrap()
        .read_to_end(&mut got)
        .unwrap();
    assert_eq!(got, setlist);

    // Same file name and size, different bytes: the old suffix is unsafe.
    let replacement = b"monday setlist".to_vec();
    assert_eq!(replacement.len(), setlist.len());
    let hash = replacement_store.put(replacement).await.unwrap();
    w.rooms
        .edit("church/drive:files", "t", |d| {
            let f = tree::resolve(d, "Studio/Setlists/sunday.setlist")
                .unwrap()
                .unwrap();
            tree::set_content(d, f.id, setlist.len() as u64, &hash).unwrap();
        })
        .await
        .unwrap();
    let req = axum::http::Request::get(format!("/s/church/{token}/zip"))
        .header("range", "bytes=1-")
        .header("if-range", &original_tag)
        .body(axum::body::Body::empty())
        .unwrap();
    let changed = app.oneshot(req).await.unwrap();
    assert_eq!(changed.status(), StatusCode::OK);
    assert_ne!(changed.headers()["etag"], original_tag);
    let bytes = axum::body::to_bytes(changed.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(bytes.len(), whole_zip.len());
}

/// What whoever makes a link is told: the files one computer alone has, by
/// computer. Not those on the node, on a second computer or on a storage
/// server; and members only.
#[tokio::test]
async fn a_links_maker_sees_what_one_computer_alone_has() {
    use drive_files::index::{IndexEntry, LocationIndex};
    use drive_files::projects::Available;
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let file = |path: &str, size: u64, sampled: &str| IndexEntry {
        path: path.into(),
        dir: false,
        size,
        mtime: 1,
        sampled: sampled.into(),
    };
    for (space, loc, entries) in [
        (
            "church",
            "church-pc",
            vec![
                file("Charts/alone.zip", 100, "a"),
                file("Charts/alone.wav", 20, ""),
                file("Charts/twice.wav", 30, "b"),
                file("Charts/kept.pdf", 50, "c"),
                file("Other.wav", 60, "d"),
            ],
        ),
        ("church", "laptop", vec![file("twice.wav", 30, "b")]),
        ("church", "shelf", vec![file("archive.wav", 40, "e")]),
        (
            "cody",
            "laptop-music",
            vec![file("AG/Stems/kick.wav", 70, "f")],
        ),
    ] {
        let index = LocationIndex {
            location: loc.into(),
            root: String::new(),
            built: 1,
            entries,
        };
        w.rooms.store.put_index(space, &index).await.unwrap();
    }
    let device = |id: &str, name: &str, role: &str| space::Device {
        id: id.into(),
        name: name.into(),
        kind: "desktop".into(),
        os: "linux".into(),
        roles: vec![role.into()],
        approved_by: String::new(),
        added: 0,
    };
    let p = w.project.clone();
    w.rooms
        .edit("church/drive:space", "t", |d| {
            space::add_device(d, &device("pc", "Church PC", "client")).unwrap();
            space::add_device(d, &device("lap", "Laptop", "client")).unwrap();
            space::add_device(d, &device("nas", "Shelf", "storage-server")).unwrap();
            space::add_location(d, &location("laptop", "lap", "/home/l")).unwrap();
            space::add_location(d, &location("shelf", "nas", "/srv/shelf")).unwrap();
            projects::add_part(d, &p, "Archive", "shelf", "").unwrap();
            let kept = Available {
                hash: "c".into(),
                size: 50,
                mtime: 1,
            };
            projects::set_available(d, "church-pc", "Charts/kept.pdf", Some(&kept)).unwrap();
        })
        .await;
    let catalog = crate::catalog::Catalog {
        rooms: w.rooms.clone(),
        blobs: drive_files::storage::StorageConfig::Memory.blobs().unwrap(),
        names: Default::default(),
        reports: Default::default(),
    };
    let app = Router::new()
        .route("/only-on", get(crate::share::only_on))
        .layer(axum::middleware::from_fn_with_state(
            w.rooms.clone(),
            crate::guard,
        ))
        .with_state(catalog);
    let url = format!("/only-on?space=church&project={}", w.project);
    for stranger in ["ts", "tb"] {
        assert_eq!(status(&app, stranger, &url).await, StatusCode::FORBIDDEN);
    }
    let none = "/only-on?space=church&project=none";
    assert_eq!(status(&app, "tc", none).await, StatusCode::NOT_FOUND);

    let ask = |url: String| {
        let app = app.clone();
        async move {
            let req = axum::http::Request::get(url)
                .header("authorization", "Bearer tc")
                .body(axum::body::Body::empty())
                .unwrap();
            let body = app.oneshot(req).await.unwrap().into_body();
            let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        }
    };
    let pc = |files: usize, bytes: i64| serde_json::json!({ "name": "Church PC", "files": files, "bytes": bytes, "online": false, "lent": false });
    let cody = serde_json::json!({ "name": "dev1", "files": 1, "bytes": 70, "online": false, "lent": true });
    assert_eq!(
        ask(url.clone()).await,
        serde_json::json!({ "only_on": [pc(2, 120), cody] })
    );
    assert_eq!(
        ask(format!("{url}&kinds=audio")).await,
        serde_json::json!({ "only_on": [cody, pc(1, 20)] })
    );
    assert_eq!(
        ask(format!("{url}&kinds=chart")).await,
        serde_json::json!({ "only_on": [] })
    );
}

/// Whether a shared file's download starts now is said to whoever may have
/// the file, and to nobody else.
#[tokio::test]
async fn a_shared_file_says_whether_it_is_ready_to_whoever_may_have_it() {
    use drive_files::index::{IndexEntry, LocationIndex};
    use drive_files::projects::{Available, Grant, Level};
    let dir = tempfile::tempdir().unwrap();
    let w = world(dir.path()).await;
    let blobs = drive_files::storage::StorageConfig::Memory.blobs().unwrap();
    let hash = blobs.put(b"ten bytes!".to_vec()).await.unwrap();
    let on_node = ["Charts/kept.zip", "Charts/kept.wav"];
    let index = LocationIndex {
        location: "church-pc".into(),
        root: String::new(),
        built: 1,
        entries: ["Charts/off.zip", "Other.zip"]
            .into_iter()
            .chain(on_node)
            .map(|p| IndexEntry {
                path: p.into(),
                dir: false,
                size: 10,
                mtime: 1,
                sampled: String::new(),
            })
            .collect(),
    };
    w.rooms.store.put_index("church", &index).await.unwrap();
    let (full, playing, gone) = (
        "0b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f",
        "1b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f",
        "2b6f6a4e-5d1c-4c8e-9d7e-2a3b4c5d6e7f",
    );
    let p = w.project.clone();
    let part = w
        .rooms
        .edit("church/drive:space", "t", |d| {
            for path in on_node {
                let a = Available {
                    hash: hash.clone(),
                    size: 10,
                    mtime: 1,
                };
                projects::set_available(d, "church-pc", path, Some(&a)).unwrap();
            }
            projects::add_share(d, full, &p, &[], "t").unwrap();
            projects::add_share_with(d, playing, &p, &[], "t", false, false).unwrap();
            let past = Grant {
                level: Level::View,
                person: String::new(),
                expires: 1,
                download: true,
            };
            projects::add_share_grant(d, gone, &p, &[], "t", &past).unwrap();
            let project = projects::projects(d).remove(0);
            let charts = |x: &projects::Part| x.location == "church-pc";
            project.parts.into_iter().find(charts).unwrap().id
        })
        .await
        .unwrap();
    let catalog = crate::catalog::Catalog {
        rooms: w.rooms.clone(),
        blobs,
        names: Default::default(),
        reports: Default::default(),
    };
    let app = Router::new()
        .route("/s/{space}/{token}/ready", get(crate::share::ready))
        .with_state(catalog);
    for (token, path, said) in [
        (full, "Charts/kept.zip", StatusCode::OK),
        (full, "Charts/off.zip", StatusCode::SERVICE_UNAVAILABLE),
        (full, "Other.zip", StatusCode::NOT_FOUND),
        (playing, "Charts/kept.wav", StatusCode::OK),
        (playing, "Charts/kept.zip", StatusCode::FORBIDDEN),
        (gone, "Charts/kept.zip", StatusCode::NOT_FOUND),
    ] {
        let url = format!("/s/church/{token}/ready?part={part}&path={path}");
        assert_eq!(status(&app, "", &url).await, said, "{url}");
    }
}
