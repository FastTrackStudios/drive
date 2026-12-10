use super::*;

#[test]
fn a_token_opens_only_unaltered_and_in_time() {
    let s = Signer::from_secret(&[7; 32]);
    let t = Target::File {
        s: "codywright".into(),
        l: "battleship-studio".into(),
        p: "Recital/Mixes/ref.ogg".into(),
    };
    let tok = s.sign(&t, 100);
    assert_eq!(s.open(&tok, 99), Some(t.clone()));
    assert_eq!(s.open(&tok, 100), None, "expired");
    // Another node's key, or a changed body, opens nothing.
    assert_eq!(Signer::from_secret(&[8; 32]).open(&tok, 0), None);
    let (body, tag) = tok.split_once('.').unwrap();
    let other = Signer::from_secret(&[8; 32]).sign(&t, 1 << 40);
    let (other_body, _) = other.split_once('.').unwrap();
    assert_eq!(s.open(&format!("{other_body}.{tag}"), 0), None);
    assert_eq!(s.open(body, 0), None);
    assert_eq!(s.open("", 0), None);
}

#[test]
fn the_key_is_made_once_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let a = Signer::at(dir.path()).unwrap();
    let b = Signer::at(dir.path()).unwrap();
    let t = Target::Blob {
        s: "x".into(),
        h: "a".repeat(64),
    };
    assert_eq!(b.open(&a.sign(&t, u64::MAX), 0), Some(t));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("media-key"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

/// The node end to end: a proxy into the media store, a signed URL for
/// it, and a range of it back through that URL with no sign-in.
#[tokio::test]
async fn a_proxy_goes_in_and_comes_back_by_range_through_a_signed_url() {
    let data = tempfile::tempdir().unwrap();
    let store = tempfile::tempdir().unwrap();
    let opts = crate::Options {
        no_iroh: true,
        no_backfill: true,
        media: Some(drive_files::storage::StorageConfig::Fs {
            root: store.path().to_string_lossy().into_owned(),
        }),
        api_at: vec!["/studio/api".into()],
        ..Default::default()
    };
    let app = crate::router(data.path(), Vec::new(), opts).await;
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let node = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(
            l,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    let http = reqwest::Client::new();
    let bytes: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
    let hash = drive_files::hash::of_bytes(&bytes);

    let r = http
        .put(format!("{node}/media/{hash}?space=codywright"))
        .body(b"not it".to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let r = http
        .put(format!("{node}/media/{hash}?space=codywright"))
        .body(bytes.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::CREATED);

    let r = http
        .post(format!("{node}/media/sign"))
        .json(&serde_json::json!({ "hash": hash }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::BAD_REQUEST, "no org named");
    let v: serde_json::Value = http
        .post(format!("{node}/media/sign?space=codywright"))
        .json(&serde_json::json!({ "hash": hash, "ttl": 999_999 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = v["url"].as_str().unwrap();
    assert!(
        v["expires"].as_u64().unwrap() <= now() + MAX_TTL,
        "ttl capped"
    );

    let r = http
        .get(format!("{node}{url}"))
        .header("range", "bytes=1000-1009")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(r.bytes().await.unwrap().as_ref(), &bytes[1000..1010]);
    let r = http.get(format!("{node}{url}")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.bytes().await.unwrap().len(), bytes.len());

    let r = http
        .get(format!("{node}/m/forged.token"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
}
