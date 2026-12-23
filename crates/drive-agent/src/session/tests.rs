use super::*;
use axum::{Json, Router, http::StatusCode, routing::post};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};

async fn issuer(calls: Arc<AtomicUsize>, replies: Vec<StatusCode>) -> Config {
    let app = Router::new()
        .route(
            "/probe",
            axum::routing::get(|h: axum::http::HeaderMap| async move {
                if h.get("authorization").is_some_and(|v| v == "Bearer next") {
                    StatusCode::OK
                } else {
                    StatusCode::UNAUTHORIZED
                }
            }),
        )
        .route(
            "/auth/refresh",
            post(move |Json(body): Json<Value>| {
                assert!(body["token"] == "first");
                let status = replies[calls.fetch_add(1, Ordering::SeqCst)];
                async move {
                    let data = if status.is_success() {
                        json!({"token":"next", "session":{"expires_at":"2027-01-31T00:00:00.123Z"}})
                    } else {
                        json!({"code":"invalid_credentials", "message":"first"})
                    };
                    (status, Json(data))
                }
            }),
        );
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    let mut cfg = crate::agent::fetch_tests::config(&format!("ws://{addr}/sync"));
    cfg.issuer = Some(format!("http://{addr}"));
    cfg.token = Some("first".into());
    cfg.token_expires = Some("2027-01-02T00:00:00+00:00".into());
    cfg
}

#[tokio::test]
async fn only_one_process_rotates_and_stale_writes_keep_the_new_session() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = issuer(calls.clone(), vec![StatusCode::OK]).await;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    cfg.save(dir).unwrap();
    let agent =
        Agent::start_waiting(dir, cfg.clone(), "test", dir.join("state"), Duration::ZERO).await;
    let now = seconds("2027-01-01T00:00:00Z").unwrap();
    assert_eq!(renew(dir, now - HALF_LIFE).await, Outcome::Idle);
    let (a, b) = tokio::join!(renew(dir, now), renew(dir, now));
    assert!([a, b].contains(&Outcome::Renewed));
    assert_eq!(renew(dir, now).await, Outcome::Idle);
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
    assert!(agent.cfg.lock().unwrap().token.as_deref() == Some("next"));
    cfg.pins.push("saved".into());
    cfg.save(dir).unwrap();
    let updated = Config::load(dir).unwrap();
    assert!(updated.token.as_deref() == Some("next"));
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

#[tokio::test]
async fn offline_retries_but_a_lost_reply_then_refusal_requires_sign_in() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cfg = issuer(
        calls.clone(),
        vec![StatusCode::BAD_GATEWAY, StatusCode::UNAUTHORIZED],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    cfg.save(dir.path()).unwrap();
    let now = seconds("2027-01-01T00:00:00Z").unwrap();
    assert_eq!(renew(dir.path(), now).await, Outcome::Retry);
    assert_eq!(renew(dir.path(), now).await, Outcome::Ended);
    assert_eq!(renew(dir.path(), now).await, Outcome::Ended);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(Config::load(dir.path()).unwrap().token.is_none());
    assert!(ended(&Config::load(dir.path()).unwrap(), now));
}

#[tokio::test]
async fn expired_never_posts_and_offline_then_back_renews() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cfg = issuer(
        calls.clone(),
        vec![StatusCode::SERVICE_UNAVAILABLE, StatusCode::OK],
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    cfg.save(dir.path()).unwrap();
    let expiry = seconds("2027-01-02T00:00:00Z").unwrap();
    assert_eq!(renew(dir.path(), expiry).await, Outcome::Ended);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(renew(dir.path(), expiry - 60).await, Outcome::Retry);
    assert_eq!(renew(dir.path(), expiry - 30).await, Outcome::Renewed);
}
