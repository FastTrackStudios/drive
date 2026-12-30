use drive_files::links::Spot;
use drive_files::tree;
use reqwest::StatusCode;

use super::find::of_a_device;
use super::node::answer;
use super::time::HOUR_MS;
use super::*;
use crate::adopt::tests::{config, device, node, songs, wait_until};

fn args(s: &[&str]) -> Vec<String> {
    s.iter().map(|s| s.to_string()).collect()
}

fn made(s: &[&str]) -> Wanted {
    match parse(&args(s)) {
        Ok(Command::Make(w)) => w,
        other => panic!("{other:?}"),
    }
}

const UTC: Zone = |_| 0;
/// 29 December 2026, 12:00 UTC.
const NOW: i64 = 1_798_545_600_000;

// ── reading what was typed ──────────────────────────────────────────

#[test]
fn a_link_offers_everything_unless_told_otherwise() {
    assert_eq!(
        made(&["share", "Mix v2.wav"]),
        Wanted {
            path: "Mix v2.wav".into(),
            ..Wanted::default()
        }
    );
    let w = made(&[
        "share",
        "--for",
        "Dana",
        "drive:Mixes/Mix v2.wav",
        "--title",
        "Night Drive",
        "--note",
        "the bridge is new",
        "--expires",
        "7d",
        "--password",
        "blue notes",
        "--limit",
        "3",
        "--view-only",
        "--no-comments",
        "--no-approve",
    ]);
    assert_eq!(
        w,
        Wanted {
            path: "drive:Mixes/Mix v2.wav".into(),
            title: "Night Drive".into(),
            to: "Dana".into(),
            note: "the bridge is new".into(),
            until: Until::After(7 * 24 * HOUR_MS),
            password: Some("blue notes".into()),
            limit: 3,
            download: false,
            comments: false,
            approve: false,
        }
    );
}

#[test]
fn a_password_without_words_is_asked_for() {
    let ask = Some(String::new());
    assert_eq!(made(&["share", "a.wav", "--password"]).password, ask);
    let w = made(&["share", "a.wav", "--password", "--limit", "1"]);
    assert_eq!((w.password, w.limit), (ask, 1));
    assert_eq!(made(&["share", "a.wav"]).password, None);
}

#[test]
fn what_makes_no_sense_is_refused() {
    for bad in [
        &["share"][..],
        &["share", "--for", "Dana"],
        &["share", "a.wav", "b.wav"],
        &["share", "a.wav", "--title"],
        &["share", "a.wav", "--title", "--for", "Dana"],
        &["share", "a.wav", "--limit", "0"],
        &["share", "a.wav", "--limit", "some"],
        &["share", "a.wav", "--expires", "soon"],
        &["share", "a.wav", "--forever"],
        &["share", "rm"],
        &["share", "rm", "a-link", "extra"],
        &["share", "rm", ""],
        &["shares", "extra"],
    ] {
        assert!(parse(&args(bad)).is_err(), "{bad:?}");
    }
}

#[test]
fn listing_and_taking_back_are_their_own_commands() {
    let list = |tokens, all| Ok(Command::List { tokens, all });
    assert_eq!(parse(&args(&["shares"])), list(false, false));
    assert_eq!(
        parse(&args(&["shares", "--show-tokens"])),
        list(true, false)
    );
    assert_eq!(
        parse(&args(&["shares", "--all", "--show-tokens"])),
        list(true, true)
    );
    for given in [
        "a-link",
        "https://drive.example.com/s/home/a-link",
        "https://drive.example.com/s/home/a-link/",
    ] {
        assert_eq!(
            parse(&args(&["share", "rm", given])),
            Ok(Command::Remove("a-link"))
        );
    }
}

// ── times ───────────────────────────────────────────────────────────

#[test]
fn an_end_is_a_while_a_date_or_never() {
    assert_eq!(Until::parse("never"), Ok(Until::Never));
    assert_eq!(Until::parse("12h"), Ok(Until::After(12 * HOUR_MS)));
    assert_eq!(Until::parse("2w"), Ok(Until::After(14 * 24 * HOUR_MS)));
    assert_eq!(
        Until::parse("2027-01-31"),
        Ok(Until::Day(recur::days("2027-01-31").unwrap()))
    );
    for bad in [
        "",
        "7",
        "0d",
        "-1d",
        "d",
        "7 days",
        "2027-02-30",
        "31.1.2027",
        "9999999999999999w",
    ] {
        assert!(Until::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn a_date_lasts_to_the_end_of_that_day_where_it_was_typed() {
    let day = Until::parse("2027-01-31").unwrap();
    let utc = day.at(NOW, UTC).unwrap();
    assert_eq!(stamp(utc, NOW, UTC), "31 Jan 2027 23:59");
    let west: Zone = |_| -5 * 3600;
    let there = day.at(NOW, west).unwrap();
    assert_eq!(there - utc, 5 * HOUR_MS);
    assert_eq!(stamp(there, NOW, west), "31 Jan 2027 23:59");
    // The clocks change that very day.
    let changing: Zone = |s| if s < 1_801_432_800 { 0 } else { 3600 };
    let at = day.at(NOW, changing).unwrap();
    assert_eq!(stamp(at, NOW, changing), "31 Jan 2027 23:59");
    assert_eq!(Until::Never.at(NOW, UTC), Ok(0));
    assert_eq!(Until::After(5).at(NOW, UTC), Ok(NOW + 5));
    let past = Until::parse("2026-12-28").unwrap();
    assert!(past.at(NOW, UTC).is_err());
}

#[test]
fn a_time_names_its_year_only_when_it_is_another() {
    assert_eq!(stamp(NOW, NOW, UTC), "29 Dec 12:00");
    let early = recur::days("2026-12-02").unwrap() * DAY_S * 1000 + 14 * HOUR_MS + 2 * 60_000;
    assert_eq!(stamp(early, NOW, UTC), "2 Dec 14:02");
    assert_eq!(stamp(early, NOW, |_| 3600), "2 Dec 15:02");
    assert_eq!(stamp(0, NOW, UTC), "1 Jan 1970 00:00");
}

// ── what the node is asked, and what it says ────────────────────────

fn mix() -> Place {
    Place {
        scope: Scope::Path,
        project: String::new(),
        at: Spot {
            location: "desk".into(),
            path: "Mixes/Mix v2.wav".into(),
        },
        name: "Mix v2.wav".into(),
    }
}

#[test]
fn a_link_is_asked_for_as_the_node_takes_it() {
    let w = Wanted {
        to: "Dana".into(),
        password: Some("blue notes".into()),
        limit: 2,
        ..Wanted::default()
    };
    assert_eq!(
        body(&mix(), &w, 77, "Sam"),
        json!({
            "scope": "path", "location": "desk", "path": "Mixes/Mix v2.wav",
            "title": "Mix v2.wav", "to": "Dana", "note": "", "kinds": [],
            "download": true, "comments": false, "approve": false,
            "expires": 77, "password": "blue notes", "limit": 2, "by": "Sam"
        })
    );
    let tree = Place {
        scope: Scope::Tree,
        at: Spot::tree("Mixes"),
        name: "Mixes".into(),
        ..mix()
    };
    let quiet = Wanted {
        title: "For the car".into(),
        comments: false,
        ..Wanted::default()
    };
    let v = body(&tree, &quiet, 0, "");
    assert_eq!((&v["scope"], &v["path"]), (&json!("tree"), &json!("Mixes")));
    assert_eq!(v["title"], "For the car");
    assert_eq!((&v["approve"], &v["password"]), (&json!(false), &json!("")));
    let project = Place {
        scope: Scope::Project,
        project: "p1".into(),
        at: Spot::default(),
        name: "Night Drive".into(),
    };
    let v = body(&project, &Wanted::default(), 0, "Sam");
    assert_eq!(v["title"], "Night Drive");
    assert_eq!(
        (&v["scope"], &v["project"]),
        (&json!("project"), &json!("p1"))
    );
    assert_eq!((v.get("location"), v.get("path")), (None, None));
}

#[test]
fn a_sender_is_a_name() {
    assert_eq!(sender(Some("sam@example.com")), "sam");
    assert_eq!(sender(Some("Sam")), "Sam");
    assert_eq!(sender(Some("Sam Reed <sam@example.com>")), "Sam Reed");
    assert_eq!(sender(None), "");
}

#[test]
fn the_nodes_own_words_are_what_is_reported() {
    let said = |s: &str| Err(Refused::Said(s.into()));
    assert_eq!(
        answer(StatusCode::CREATED, "{\"a\":1}"),
        Ok(json!({ "a": 1 }))
    );
    assert_eq!(answer(StatusCode::NO_CONTENT, ""), Ok(Value::Null));
    assert_eq!(
        answer(StatusCode::NOT_FOUND, "{\"error\":\"no such folder\"}"),
        said("no such folder")
    );
    assert_eq!(
        answer(StatusCode::FORBIDDEN, "not one of your orgs"),
        said("not one of your orgs")
    );
    assert_eq!(
        answer(StatusCode::UNAUTHORIZED, "sign in"),
        said("sign in (`drive sign-in`)")
    );
    assert_eq!(
        answer(StatusCode::BAD_GATEWAY, "<html></html>"),
        said("the node answered 502 Bad Gateway")
    );
    for (status, text) in [
        (StatusCode::NOT_FOUND, ""),
        (StatusCode::METHOD_NOT_ALLOWED, ""),
        (StatusCode::OK, "<!DOCTYPE html>"),
    ] {
        assert_eq!(answer(status, text), Err(Refused::TooOld), "{status}");
    }
    assert_eq!(
        Refused::TooOld.to_string(),
        "This Drive server is too old to make links from here"
    );
}

#[test]
fn a_links_address_is_one_segment_a_part() {
    let mut cfg = config("http://127.0.0.1:9", "studio", "Studio PC");
    cfg.space = "night drive".into();
    let links = Links::with(&cfg, reqwest::Client::new());
    assert_eq!(
        links.url(None).unwrap().as_str(),
        "http://127.0.0.1:9/links/night%20drive"
    );
    assert_eq!(
        links.url(Some("a/b")).unwrap().as_str(),
        "http://127.0.0.1:9/links/night%20drive/a%2Fb"
    );
}

// ── what is printed ─────────────────────────────────────────────────

fn row() -> Value {
    json!({
        "token": "0123456789abcdef", "url": "https://drive.example.com/s/home/0123456789abcdef",
        "scope": "path", "title": "Mix v2.wav", "to": "Dana", "note": "", "by": "Sam",
        "created": NOW, "expires": 0, "limit": 0, "locked": false,
        "download": true, "comments": true, "approve": true, "state": "works", "old": false,
        "activity": {
            "opens": 3, "last_open": NOW - 24 * HOUR_MS, "downloads": 1,
            "last_download": NOW, "last_by": "Dana", "visits": []
        }
    })
}

#[test]
fn a_link_is_one_line_and_keeps_its_token_to_itself() {
    let r = Row::read(&row());
    assert!(!r.ended());
    assert_eq!(
        line(&r, false, NOW, UTC),
        "Mix v2.wav · for Dana · works · opened 3 times, last 28 Dec 12:00 · downloaded once · never expires"
    );
    assert!(
        line(&r, true, NOW, UTC)
            .ends_with(" · 0123456789abcdef · https://drive.example.com/s/home/0123456789abcdef")
    );
}

#[test]
fn a_link_says_what_came_of_it() {
    let mut v = row();
    v["to"] = json!("");
    v["title"] = json!("Mix\u{1b}[2J");
    v["state"] = json!("expired");
    v["expires"] = json!(NOW - 1);
    v["limit"] = json!(5);
    v["activity"] = json!({ "opens": 1, "last_open": NOW, "downloads": 2 });
    let r = Row::read(&v);
    assert!(r.ended());
    assert_eq!(
        line(&r, false, NOW, UTC),
        "Mix [2J · expired · opened once, 29 Dec 12:00 · downloaded 2 of 5 times · until 29 Dec 11:59"
    );
    v["activity"] = json!({});
    v["download"] = json!(false);
    let r = Row::read(&v);
    assert_eq!(opened(&r, NOW, UTC), "not opened yet");
    assert_eq!(downloaded(&r), "view only");
    v["download"] = json!(true);
    v["limit"] = Value::Null;
    assert_eq!(downloaded(&Row::read(&v)), "not downloaded");
}

#[test]
fn the_registrys_links_are_listed_and_taken_back_by_token() {
    let doc = LoroDoc::new();
    let a = projects::add_project(&doc, "Night Drive", "music").unwrap();
    let b = projects::add_project(&doc, "Day Off", "music").unwrap();
    let first = "link-for-night-drive";
    let other = "link-for-day-off-only";
    projects::add_share(&doc, first, &a, &[], "Sam").unwrap();
    projects::add_share(&doc, other, &b, &[], "Sam").unwrap();
    projects::set_share_keep(&doc, other, true).unwrap();
    let lines = registry_lines(&doc, false, false);
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("Day Off") && l.ends_with("kept on the server"))
    );
    assert_eq!(lines.len(), 2);
    assert!(lines.iter().all(|s| !s.contains("link-for-")));
    assert!(
        registry_lines(&doc, true, false)
            .iter()
            .any(|s| s.contains("Night Drive") && s.contains(first))
    );
    assert!(registry_remove(&doc, "link-for-night").is_err());
    assert!(projects::share(&doc, first).is_some());
    registry_remove(&doc, first).unwrap();
    assert!(projects::share(&doc, first).is_none());
    assert!(projects::share(&doc, other).is_some());
    assert_eq!(registry_lines(&doc, true, true).len(), 1);
    assert!(registry_remove(&doc, first).is_err());
}

// ── against a node ──────────────────────────────────────────────────

#[test]
fn a_path_under_devices_names_a_computers_location() {
    assert_eq!(
        of_a_device("Devices/Studio PC/Locations/Songs/Song A/kick.wav"),
        Some(("Studio PC", "Songs", "Song A/kick.wav"))
    );
    assert_eq!(
        of_a_device("Devices/Studio PC/Locations/Songs"),
        Some(("Studio PC", "Songs", ""))
    );
    assert_eq!(of_a_device("Devices/Studio PC/Disks/Home/x.wav"), None);
    assert_eq!(of_a_device("Mixes/Mix v2.wav"), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_is_found_wherever_it_was_named_from() {
    let (url, _data) = node().await;
    let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = device(&url, dir.path(), "studio", "Studio PC").await;
    let songs = songs(disk.path());
    let loc = a.add_location("Songs", &songs).unwrap();
    a.index_location(&loc).await.unwrap();

    let kick = songs.join("Song A/Audio/kick.wav");
    let found = find(&a, kick.to_str().unwrap()).await.unwrap();
    assert_eq!(found.scope, Scope::Path);
    assert_eq!(found.name, "kick.wav");
    assert_eq!(
        found.at,
        Spot {
            location: loc.id.clone(),
            path: "Song A/Audio/kick.wav".into()
        }
    );
    let named = find(&a, "songs:Song A/Audio/kick.wav").await.unwrap();
    assert_eq!(named, found);
    let folder = find(&a, "Songs:Song A").await.unwrap();
    assert_eq!(
        (folder.at.path.as_str(), folder.name.as_str()),
        ("Song A", "Song A")
    );
    let whole = find(&a, songs.to_str().unwrap()).await.unwrap();
    assert_eq!((whole.at.path.as_str(), whole.name.as_str()), ("", "Songs"));

    let new = songs.join("Mix v3.wav");
    std::fs::write(&new, b"eight bars").unwrap();
    let why = find(&a, new.to_str().unwrap()).await.unwrap_err();
    assert!(why.contains("not indexed yet"), "{why}");
    let outside = disk.path().join("elsewhere.txt");
    std::fs::write(&outside, b"words").unwrap();
    let why = find(&a, outside.to_str().unwrap()).await.unwrap_err();
    assert!(why.contains("drive location add"), "{why}");
    assert!(find(&a, "Songs:../elsewhere.txt").await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_path_of_the_drive_is_the_trees_or_its_adopted_folders() {
    let (url, _data) = node().await;
    let (dir, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let a = device(&url, dir.path(), "studio", "Studio PC").await;
    let mixes = tree::mkdir(&a.files, None, "Mixes").unwrap();
    tree::create_file(&a.files, Some(mixes), "Mix v2.wav").unwrap();
    for name in ["drive:Mixes/Mix v2.wav", "Mixes/Mix v2.wav"] {
        let p = find(&a, name).await.unwrap();
        assert_eq!((p.scope, p.name.as_str()), (Scope::Tree, "Mix v2.wav"));
        assert_eq!(p.at, Spot::tree("Mixes/Mix v2.wav"));
    }
    let adopted = a.adopt(&songs(disk.path()), "Studio/Songs").await.unwrap();
    let p = find(&a, "drive:Studio/Songs/Song B").await.unwrap();
    assert_eq!(p.scope, Scope::Path);
    assert_eq!(
        (p.at.location, p.at.path),
        (adopted.location.id, "Song B".into())
    );

    let night = projects::add_project(&a.space, "Night Drive", "music").unwrap();
    let p = find(&a, "project:night drive").await.unwrap();
    assert_eq!((p.scope, p.project), (Scope::Project, night));
    for bad in [
        "drive:",
        "drive:Mixes/none.wav",
        "no/such/thing",
        "project:none",
    ] {
        assert!(find(&a, bad).await.is_err(), "{bad}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_is_made_listed_and_taken_back() {
    let (url, _data) = node().await;
    let dir = tempfile::tempdir().unwrap();
    let a = device(&url, dir.path(), "studio", "Studio PC").await;
    let bytes = b"eight bars".to_vec();
    let hash = blake3::hash(&bytes).to_hex().to_string();
    let put = a.http().put(format!("{url}/blobs/{hash}")).body(bytes);
    assert!(put.send().await.unwrap().status().is_success());
    let mixes = tree::mkdir(&a.files, None, "Mixes").unwrap();
    let file = tree::create_file(&a.files, Some(mixes), "Mix v2.wav").unwrap();
    tree::set_content(&a.files, file, 10, &hash).unwrap();
    a.commit_files();
    assert!(a.drive.held_by_node(&a.files_id, joining::READBACK).await);

    let w = Wanted {
        path: "drive:Mixes/Mix v2.wav".into(),
        to: "Dana".into(),
        ..Wanted::default()
    };
    let links = Links::of(&a);
    let made = links.make(&prepare(&a, &w).await.unwrap()).await.unwrap();
    assert!(made.url.contains("/s/home/"), "{}", made.url);
    assert!(!made.elsewhere);
    let row = Row::read(&links.all().await.unwrap()[0]);
    assert_eq!(
        (row.title.as_str(), row.to.as_str()),
        ("Mix v2.wav", "Dana")
    );
    assert_eq!(row.token, token_of(&made.url));
    assert!(!row.ended());
    links.take_back(&row.token).await.unwrap();
    let row = Row::read(&links.all().await.unwrap()[0]);
    assert_eq!(row.state, "taken back");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registry_link_taken_back_reaches_the_node_and_the_owner() {
    let (url, _data) = node().await;
    let owner_dir = tempfile::tempdir().unwrap();
    let owner = device(&url, owner_dir.path(), "owner", "Owner").await;
    let token = "project-link-to-take-back";
    let project = projects::add_project(&owner.space, "Night Drive", "music").unwrap();
    projects::add_share(&owner.space, token, &project, &[], "Sam").unwrap();
    owner.commit_space();
    joining::node_holds(&owner, joining::READBACK)
        .await
        .unwrap();
    let cli = tempfile::tempdir().unwrap();
    config(&url, "other", "Other").save(cli.path()).unwrap();
    Box::pin(crate::run(cli.path(), &args(&["share", "rm", token])))
        .await
        .unwrap();
    wait_until("the owner sees it gone", || {
        projects::share(&owner.space, token).is_none()
    })
    .await;
}
