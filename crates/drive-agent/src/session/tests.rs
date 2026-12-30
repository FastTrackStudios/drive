use super::*;
use axum::{Json, Router, http::StatusCode, routing::get, routing::post};
use drive_files::space;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

const FIRST: &str = "first-session-token";
const NEXT: &str = "next-session-token";

/// A stand-in issuer, that is also the node naming it, and the config of a
/// device signed in with [`FIRST`]. A renewal gives [`NEXT`], the same
/// session however often it is asked for; a 502 is one whose answer was
/// lost on the way.
async fn issuer(calls: Arc<AtomicUsize>, replies: Vec<StatusCode>) -> Config {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let url = format!("http://{addr}");
    let named = url.clone();
    let app = Router::new()
        .route(
            "/orgs",
            get(move || async move { Json(json!({ "auth": { "issuer": named } })) }),
        )
        .route(
            "/probe",
            get(|h: axum::http::HeaderMap| async move {
                let next = format!("Bearer {NEXT}");
                if h.get("authorization").is_some_and(|v| *v == next) {
                    StatusCode::OK
                } else {
                    StatusCode::UNAUTHORIZED
                }
            }),
        )
        .route(
            "/auth/refresh",
            post(move |Json(body): Json<Value>| {
                let token = body["token"].as_str().unwrap().to_string();
                assert!([FIRST, NEXT].contains(&token.as_str()));
                let status = replies[calls.fetch_add(1, Ordering::SeqCst)];
                async move {
                    // Long enough for another process to ask meanwhile.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    let data = if status.is_success() {
                        json!({"token":NEXT, "session":{
                            "created_at":"2027-01-01T00:00:00Z",
                            "expires_at":"2027-01-31T00:00:00.123Z",
                        }})
                    } else {
                        json!({"code":"invalid_credentials", "message":token})
                    };
                    (status, Json(data))
                }
            }),
        );
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let mut cfg = crate::agent::fetch_tests::config(&format!("ws://{addr}/sync"));
    cfg.issuer = Some(url);
    cfg.token = Some(FIRST.into());
    cfg.token_expires = Some("2027-01-02T00:00:00+00:00".into());
    cfg
}

/// This device's agent over the config saved in `dir`.
async fn agent(dir: &Path, cfg: &Config) -> Agent {
    Agent::start_waiting(dir, cfg.clone(), "test", dir.join("state"), Duration::ZERO).await
}

fn at(time: &str) -> i64 {
    seconds(time).unwrap()
}

fn saved_token(dir: &Path) -> Option<String> {
    Config::load(dir).unwrap().token
}

#[tokio::test]
async fn only_one_process_rotates_and_stale_writes_keep_the_new_session() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = issuer(calls.clone(), vec![StatusCode::OK]).await;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    cfg.save(dir).unwrap();
    let agent = agent(dir, &cfg).await;
    let now = at("2027-01-01T00:00:00Z");
    let (one, other) = (Unsaved::default(), Unsaved::default());
    assert_eq!(
        renew(dir, now - HALF_LIFE, false, &one).await,
        Outcome::Idle
    );
    let (a, b) = tokio::join!(renew(dir, now, false, &one), renew(dir, now, false, &other));
    assert!([a, b].contains(&Outcome::Renewed));
    assert_eq!(renew(dir, now, false, &one).await, Outcome::Idle);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let url = format!("{}/probe", cfg.issuer.as_deref().unwrap());
    assert_eq!(
        agent.http().get(&url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    follow(&agent);
    assert_eq!(
        agent.http().get(&url).send().await.unwrap().status(),
        StatusCode::OK
    );
    assert!(agent.cfg.lock().unwrap().token.as_deref() == Some(NEXT));
    cfg.pins.push("saved".into());
    cfg.save(dir).unwrap();
    let updated = Config::load(dir).unwrap();
    assert!(updated.token.as_deref() == Some(NEXT));
    assert_eq!(updated.pins, ["saved"]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            dir.join("config.json")
                .metadata()
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

/// The folder [`command`] renews in.
const DIR: &str = "DRIVE_SESSION_TEST_DIR";

#[tokio::test(flavor = "multi_thread")]
async fn two_processes_at_once_ask_the_issuer_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cfg = issuer(calls.clone(), vec![StatusCode::OK; 2]).await;
    let dir = tempfile::tempdir().unwrap();
    cfg.save(dir.path()).unwrap();
    let exe = std::env::current_exe().unwrap();
    let children: Vec<std::process::Child> = (0..2)
        .map(|_| {
            std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "session::tests::command",
                    "--ignored",
                    "--test-threads=1",
                ])
                .env(DIR, dir.path())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    for c in children {
        let out = tokio::task::spawn_blocking(move || c.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            out.status.success(),
            "a process failed ({}):\n{}{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(saved_token(dir.path()).as_deref() == Some(NEXT));
}

/// One daemon beside another: run only by the test above, as a process of
/// its own.
#[tokio::test]
#[ignore = "run by two_processes_at_once_ask_the_issuer_once"]
async fn command() {
    let Some(dir) = std::env::var_os(DIR) else {
        return;
    };
    let now = at("2027-01-01T00:00:00Z");
    let outcome = renew(Path::new(&dir), now, false, &Unsaved::default()).await;
    assert!(
        matches!(outcome, Outcome::Renewed | Outcome::Idle),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn a_lost_answer_asked_for_again_in_time_keeps_the_device_signed_in() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cfg = issuer(
        calls.clone(),
        vec![
            StatusCode::BAD_GATEWAY,
            StatusCode::BAD_GATEWAY,
            StatusCode::OK,
        ],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    cfg.save(dir.path()).unwrap();
    let agent = agent(dir.path(), &cfg).await;
    let (now, start) = (at("2027-01-01T00:00:00Z"), Instant::now());
    let mut keeper = Keeper::default();
    let mut waits = Vec::new();
    for _ in 0..3 {
        waits.push(keeper.look(&agent, now, start).await);
    }
    assert_eq!(waits, [retry_wait(1), retry_wait(2), LOOK_EVERY]);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(saved_token(dir.path()).as_deref() == Some(NEXT));
    assert!(agent.cfg.lock().unwrap().token.as_deref() == Some(NEXT));
}

/// Offline for hours, then back, and the first answer is lost: it is asked
/// for again while it can be had, not at the pace of a long outage.
#[tokio::test]
async fn an_answer_lost_after_a_long_outage_is_asked_for_in_time() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = issuer(calls, vec![StatusCode::BAD_GATEWAY; 2]).await;
    let there = cfg.issuer.replace("http://127.0.0.1:1".into());
    let dir = tempfile::tempdir().unwrap();
    cfg.save(dir.path()).unwrap();
    let agent = agent(dir.path(), &cfg).await;
    let (now, start) = (at("2027-01-01T00:00:00Z"), Instant::now());
    let mut keeper = Keeper::default();
    for failed in 1..=10 {
        assert_eq!(keeper.look(&agent, now, start).await, retry_wait(failed));
    }
    cfg.issuer = there;
    cfg.write_config(dir.path()).unwrap();
    assert_eq!(keeper.look(&agent, now, start).await, retry_wait(1));
    assert_eq!(keeper.look(&agent, now, start).await, retry_wait(2));
}

/// The disk is full and the session good for two weeks: the issuer is not
/// asked for one that could not be kept.
#[tokio::test]
async fn a_full_disk_does_not_cost_a_session_that_still_works() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = issuer(calls.clone(), vec![StatusCode::OK]).await;
    cfg.token_expires = Some("2027-01-14T00:00:00Z".into());
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    cfg.save(dir).unwrap();
    let in_the_way = dir.join("config.lock");
    std::fs::remove_file(&in_the_way).unwrap();
    std::fs::create_dir(&in_the_way).unwrap();
    let (now, unsaved) = (at("2027-01-01T00:00:00Z"), Unsaved::default());
    assert_eq!(renew(dir, now, false, &unsaved).await, Outcome::Retry);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    std::fs::remove_dir(&in_the_way).unwrap();
    assert_eq!(renew(dir, now, false, &unsaved).await, Outcome::Renewed);
}

#[tokio::test]
async fn a_lost_answer_asked_for_too_late_requires_sign_in() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cfg = issuer(
        calls.clone(),
        vec![StatusCode::BAD_GATEWAY, StatusCode::UNAUTHORIZED],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    cfg.save(dir.path()).unwrap();
    let agent = agent(dir.path(), &cfg).await;
    let (now, start) = (at("2027-01-01T00:00:00Z"), Instant::now());
    let mut keeper = Keeper::default();
    assert_eq!(keeper.look(&agent, now, start).await, retry_wait(1));
    // It has ended: looked at now and then, and never asked about again.
    for _ in 0..2 {
        assert_eq!(keeper.look(&agent, now, start).await, LOOK_EVERY);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let cfg = Config::load(dir.path()).unwrap();
    assert!(cfg.token.is_none());
    assert!(ended(&cfg, now));
}

/// Tries that each wait for the issuer as long as they may still come
/// while it repeats a lost answer; later ones are further and further apart.
#[test]
fn a_lost_answer_is_asked_for_again_at_once_and_then_less_often() {
    let mut began = Duration::ZERO;
    for failed in 1..=3 {
        began += TIMEOUT + retry_wait(failed);
        assert!(began + TIMEOUT <= REPEATS, "try {failed} is too late");
    }
    let secs: Vec<u64> = (1..=10).map(|n| retry_wait(n).as_secs()).collect();
    assert_eq!(secs, [5, 10, 20, 40, 60, 120, 240, 480, 600, 600]);
}

#[tokio::test]
async fn expired_never_posts_and_offline_then_back_renews() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = issuer(
        calls.clone(),
        vec![StatusCode::SERVICE_UNAVAILABLE, StatusCode::OK],
    )
    .await;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let unsaved = Unsaved::default();
    let expiry = at("2027-01-02T00:00:00Z");
    // Nothing listens where the issuer was.
    let there = cfg.issuer.replace("http://127.0.0.1:1".into());
    cfg.save(dir).unwrap();
    assert_eq!(
        renew(dir, expiry - 90, false, &unsaved).await,
        Outcome::Retry
    );
    cfg.issuer = there;
    cfg.save(dir).unwrap();
    assert_eq!(renew(dir, expiry, false, &unsaved).await, Outcome::Ended);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        renew(dir, expiry - 60, false, &unsaved).await,
        Outcome::Lost
    );
    assert_eq!(
        renew(dir, expiry - 30, false, &unsaved).await,
        Outcome::Renewed
    );
}

#[tokio::test]
async fn a_session_is_renewed_at_half_of_its_own_life() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = issuer(calls.clone(), vec![StatusCode::OK]).await;
    // A week, less than half of the usual 30 days.
    cfg.token_since = Some("2027-01-01T00:00:00Z".into());
    cfg.token_expires = Some("2027-01-08T00:00:00Z".into());
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    cfg.save(dir).unwrap();
    let unsaved = Unsaved::default();
    for (day, outcome) in [
        (2, Outcome::Idle),
        (4, Outcome::Idle),
        (5, Outcome::Renewed),
    ] {
        let now = at(&format!("2027-01-0{day}T00:00:00Z"));
        assert_eq!(renew(dir, now, false, &unsaved).await, outcome, "{day}");
    }
    let since = Config::load(dir).unwrap().token_since;
    assert_eq!(since.as_deref(), Some("2027-01-01T00:00:00Z"));
}

/// Asked whatever the clock says: a session ended before its time is found
/// out, and one that only seems over is renewed.
#[tokio::test]
async fn a_forced_ask_goes_by_the_issuer_and_not_by_the_clock() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let unsaved = Unsaved::default();

    let calls = Arc::new(AtomicUsize::new(0));
    let cfg = issuer(calls.clone(), vec![StatusCode::UNAUTHORIZED]).await;
    cfg.save(dir).unwrap();
    let now = at("2026-12-10T00:00:00Z");
    assert_eq!(renew(dir, now, false, &unsaved).await, Outcome::Idle);
    for _ in 0..2 {
        assert_eq!(renew(dir, now, true, &unsaved).await, Outcome::Ended);
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let ended = Config::load(dir).unwrap();
    assert!(ended.token.is_none());
    assert_eq!(end(&ended), Some(now), "it ended when that was found out");

    // This clock is weeks ahead: also of the renewed session's end.
    let calls = Arc::new(AtomicUsize::new(0));
    let cfg = issuer(calls.clone(), vec![StatusCode::OK]).await;
    cfg.write_config(dir).unwrap();
    let now = at("2027-02-10T00:00:00Z");
    assert_eq!(renew(dir, now, false, &unsaved).await, Outcome::Ended);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(renew(dir, now, true, &unsaved).await, Outcome::Renewed);
    assert!(saved_token(dir).as_deref() == Some(NEXT));
}

/// A node that knows no session `issuer` gave.
async fn refusing_node(issuer: &str) -> (String, tempfile::TempDir) {
    let data = tempfile::tempdir().unwrap();
    let opts = drive_node::Options {
        issuer: Some(issuer.into()),
        no_backfill: true,
        no_iroh: true,
        ..Default::default()
    };
    let app = drive_node::router(data.path(), Vec::new(), opts).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/sync", l.local_addr().unwrap());
    let app = app.into_make_service_with_connect_info::<std::net::SocketAddr>();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    (url, data)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_the_node_refuses_is_asked_about_every_ten_minutes_at_most() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = issuer(
        calls.clone(),
        vec![
            StatusCode::BAD_GATEWAY,
            StatusCode::BAD_GATEWAY,
            StatusCode::UNAUTHORIZED,
        ],
    )
    .await;
    let (url, _data) = refusing_node(cfg.issuer.as_deref().unwrap()).await;
    cfg.node = url;
    let dir = tempfile::tempdir().unwrap();
    cfg.save(dir.path()).unwrap();
    let agent = agent(dir.path(), &cfg).await;
    tokio::time::timeout(Duration::from_secs(20), agent.drive.refused())
        .await
        .unwrap();

    // By the clock it is good for weeks.
    let (now, start) = (at("2026-12-10T00:00:00Z"), Instant::now());
    let mut keeper = Keeper::default();
    // A lost answer is asked for again while it can be had, no longer.
    for (after, wait, asked) in [
        (0, retry_wait(1), 1),
        (5, retry_wait(2), 2),
        (130, LOOK_EVERY, 2),
        (599, LOOK_EVERY, 2),
        (600, LOOK_EVERY, 3),
        (1300, LOOK_EVERY, 3),
    ] {
        let then = start + Duration::from_secs(after);
        assert_eq!(
            keeper.look(&agent, now, then).await,
            wait,
            "after {after} s"
        );
        assert_eq!(calls.load(Ordering::SeqCst), asked, "after {after} s");
    }
    assert!(saved_token(dir.path()).is_none());
}

#[tokio::test]
async fn a_session_that_cannot_be_saved_is_used_and_saved_later() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cfg = issuer(calls.clone(), vec![StatusCode::OK]).await;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    cfg.save(dir).unwrap();
    let agent = agent(dir, &cfg).await;
    // The config can be read and not written, as on a full disk.
    let in_the_way = dir.join("config.lock");
    std::fs::remove_file(&in_the_way).unwrap();
    std::fs::create_dir(&in_the_way).unwrap();

    // The old one ends today, so it is asked for all the same.
    let (now, start) = (at("2027-01-01T12:00:00Z"), Instant::now());
    let mut keeper = Keeper::default();
    for failed in 1..=3 {
        assert_eq!(keeper.look(&agent, now, start).await, retry_wait(failed));
        // The watcher reads the config, and does not go back to the old one.
        follow(&agent);
        assert!(agent.cfg.lock().unwrap().token.as_deref() == Some(NEXT));
        assert!(saved_token(dir).as_deref() == Some(FIRST));
    }
    let url = format!("{}/probe", cfg.issuer.as_deref().unwrap());
    let answer = agent.http().get(&url).send().await.unwrap();
    assert_eq!(answer.status(), StatusCode::OK);
    // Another process does not ask with the session that has ended.
    let other = Unsaved::default();
    assert_eq!(renew(dir, now, false, &other).await, Outcome::Idle);

    std::fs::remove_dir(&in_the_way).unwrap();
    assert_eq!(keeper.look(&agent, now, start).await, LOOK_EVERY);
    assert!(saved_token(dir).as_deref() == Some(NEXT));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(renew(dir, now, false, &other).await, Outcome::Idle);
}

#[tokio::test]
async fn a_sign_in_saved_without_its_issuer_is_renewed_too() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = issuer(calls.clone(), vec![StatusCode::OK]).await;
    let named = cfg.issuer.take();
    let dir = tempfile::tempdir().unwrap();
    cfg.save(dir.path()).unwrap();
    let agent = agent(dir.path(), &cfg).await;
    let now = at("2027-01-01T00:00:00Z");
    Keeper::default().look(&agent, now, Instant::now()).await;
    let saved = Config::load(dir.path()).unwrap();
    assert_eq!(saved.issuer, named);
    assert!(saved.token.as_deref() == Some(NEXT));
}

#[tokio::test]
async fn the_registry_says_when_this_devices_sign_in_ends() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cfg = issuer(calls, vec![StatusCode::BAD_GATEWAY, StatusCode::OK]).await;
    let dir = tempfile::tempdir().unwrap();
    cfg.save(dir.path()).unwrap();
    let agent = agent(dir.path(), &cfg).await;
    let me = crate::agent::this_device(&cfg.device_id, &cfg.device_name);
    space::add_device(&agent.space, &me).unwrap();
    agent.commit_space();
    let later = at("2028-01-01T00:00:00Z") * 1000;
    let said = || space::sign_in(&agent.space, &cfg.device_id, false, later);
    let (now, start) = (at("2027-01-01T00:00:00Z"), Instant::now());
    let mut keeper = Keeper::default();
    for end in ["2027-01-02T00:00:00Z", "2027-01-31T00:00:00Z"] {
        keeper.look(&agent, now, start).await;
        assert_eq!(said(), Some(space::SignIn::Ended(at(end) * 1000)));
    }
    // Said once, not at every look.
    let written = agent.space.oplog_vv();
    keeper.look(&agent, now, start).await;
    assert_eq!(agent.space.oplog_vv(), written);
}

#[test]
fn status_says_until_when_and_that_a_renewal_is_late() {
    let mut cfg = crate::agent::fetch_tests::config("ws://127.0.0.1:1/sync");
    let on = |cfg: &Config, day: &str| line(cfg, at(&format!("{day}T12:00:00Z")));
    assert_eq!(on(&cfg, "2027-01-10"), None, "no sign-in, none needed");
    cfg.token = Some(NEXT.into());
    cfg.token_since = Some("2027-01-01T00:00:00Z".into());
    cfg.token_expires = Some("2027-01-31T00:00:00Z".into());
    cfg.signed_in_as = Some("sam@example.com".into());
    assert_eq!(
        on(&cfg, "2027-01-10").as_deref(),
        Some("Signed in as sam@example.com until 2027-01-31")
    );
    assert_eq!(
        on(&cfg, "2027-01-20").as_deref(),
        Some("Signed in as sam@example.com until 2027-01-31, could not renew since 2027-01-16")
    );
    let over = "Session ended on 2027-01-31: run `drive sign-in` on this device.";
    assert_eq!(on(&cfg, "2027-02-01").as_deref(), Some(over));
    cfg.token = None;
    assert_eq!(on(&cfg, "2027-02-01").as_deref(), Some(over));
    assert_eq!(
        on(&cfg, "2027-01-20").as_deref(),
        Some("Session ended: run `drive sign-in` on this device."),
        "not on a day to come"
    );
}

/// What was logged.
#[derive(Clone, Default)]
struct Buf(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Buf {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn no_token_is_ever_logged() {
    let logged = Buf::default();
    let out = logged.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || out.clone())
        .with_ansi(false)
        .finish();
    // This thread's: the test's runtime has no other.
    // With one subscriber, tracing asks only the thread that comes to a line
    // first whether it is wanted: a test beside this one would switch it off.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let _here = tracing::subscriber::set_default(subscriber);

    let calls = Arc::new(AtomicUsize::new(0));
    let cfg = issuer(
        calls,
        vec![
            StatusCode::BAD_GATEWAY,
            StatusCode::OK,
            StatusCode::UNAUTHORIZED,
        ],
    )
    .await;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    cfg.save(dir).unwrap();
    let agent = agent(dir, &cfg).await;
    let (now, start) = (at("2027-01-01T12:00:00Z"), Instant::now());
    let mut keeper = Keeper::default();
    // No answer; one that cannot be saved; saved; refused.
    keeper.look(&agent, now, start).await;
    let in_the_way = dir.join("config.lock");
    std::fs::remove_file(&in_the_way).unwrap();
    std::fs::create_dir(&in_the_way).unwrap();
    keeper.look(&agent, now, start).await;
    std::fs::remove_dir(&in_the_way).unwrap();
    keeper.look(&agent, now, start).await;
    renew(dir, now, true, &agent.unsaved).await;
    keeper.look(&agent, now, start).await;

    let logged = String::from_utf8(logged.0.lock().unwrap().clone()).unwrap();
    for said in [
        "could not renew this device's session",
        "could not save this device's renewed session",
        "renewed this device's session",
        "this device needs `drive sign-in`",
    ] {
        assert!(logged.contains(said), "not logged: {said}");
    }
    assert!(!logged.contains(FIRST) && !logged.contains(NEXT));
}
