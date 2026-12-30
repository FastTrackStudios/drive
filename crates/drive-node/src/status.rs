//! Liveness is cheap and public. Diagnostics use the catalog guard and
//! show agents only for the space that guard checked.
use crate::Rooms;
use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, Uri},
    routing::get,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

pub(super) fn routes(rooms: Arc<Rooms>, data: PathBuf) -> Router {
    Router::new()
        .route("/status", get(status))
        .layer(axum::middleware::from_fn_with_state(
            rooms.clone(),
            crate::guard,
        ))
        .with_state((rooms, data))
}

async fn status(
    State((rooms, data)): State<(Arc<Rooms>, PathBuf)>,
    uri: Uri,
) -> Result<(StatusCode, Json<Value>), StatusCode> {
    let org = crate::org_of_request(&uri)?;
    let query = crate::query_map(&uri);
    let protected = match (&org, query.get("location")) {
        (Some(space), Some(id)) if !id.is_empty() => {
            rooms
                .read(&drive_files::space_doc(space), |d| {
                    drive_files::space::locations(d)
                        .into_iter()
                        .find(|l| {
                            l.id == *id
                                && !l.device.is_empty()
                                && l.storage.is_empty()
                                && l.mirror_of.is_empty()
                                && drive_files::space::stays_home(d, id)
                        })
                        .map(|l| json!({"id":l.id, "device":l.device}))
                })
                .await
        }
        _ => None,
    };
    let agents = match org {
        Some(space) => rooms.agent_status(&space).await,
        None => Vec::new(),
    };
    // Check both the live connection and whether a restart could still open
    // the file. A dropped pool connection or stalled mount must not hold up
    // a diagnostic request indefinitely. Never return the path or SQL error.
    let disk = tokio::task::spawn_blocking(move || {
        let db = std::fs::File::open(data.join("drive.db"))
            .ok()
            .and_then(|f| f.metadata().ok())
            .filter(|m| m.is_file())
            .map(|m| m.len());
        let blobs = data.join("blobs");
        let free = drive_files::room::space(&blobs).map(|(_, free)| free);
        (db, blobs.is_dir(), free)
    });
    let wait = Duration::from_secs(3);
    let (disk, probe) = tokio::join!(
        tokio::time::timeout(wait, disk),
        tokio::time::timeout(wait, rooms.store.probe())
    );
    let (bytes, blobs, free) = disk.ok().and_then(Result::ok).unwrap_or_default();
    let reachable = bytes.is_some() && matches!(probe, Ok(Ok(())));
    let ok = reachable && blobs && free != Some(0);
    // What a node that answers signed-in people alone would refuse.
    let open_reads = match tokio::time::timeout(wait, rooms.store.open_reads(200)).await {
        Ok(Ok(counts)) => counts,
        _ => Vec::new(),
    };
    let tick = rooms.rules_tick_ms.load(Ordering::Relaxed);
    let transfer = rooms.transfer.get();
    let relay = transfer.and_then(|t| t.fetcher.relay());
    let body = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "protocol":drive_proto::VERSION,
        "capabilities":drive_proto::CAPABILITIES,
        "store":{"reachable":reachable,"bytes":bytes},
        "blob_dir_reachable":blobs,
        "blob_free_bytes":free,
        "iroh_endpoint":transfer.map(|t|t.id()),
        "relay":relay.map(|(url,connected)|json!({"url":url,"connected":connected})),
        "agents":agents,
        "protected_location":protected,
        "open_reads":open_reads,
        "rules_tick_ms":(tick!=0).then_some(tick),
    });
    Ok((
        if ok {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        },
        Json(body),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    async fn ask(app: &Router, url: &str) -> (StatusCode, Vec<u8>) {
        let req = Request::get(url).body(Body::empty()).unwrap();
        let r = app.clone().oneshot(req).await.unwrap();
        (
            r.status(),
            axum::body::to_bytes(r.into_body(), 65536)
                .await
                .unwrap()
                .to_vec(),
        )
    }

    #[tokio::test]
    async fn status_reports_an_unopenable_store_without_breaking_liveness() {
        let dir = tempfile::tempdir().unwrap();
        let opts = crate::Options {
            no_iroh: true,
            no_backfill: true,
            ..Default::default()
        };
        let app = crate::router(dir.path(), vec![], opts).await;
        let (code, body) = ask(&app, "/status?space=music").await;
        assert_eq!(code, StatusCode::OK);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["protocol"], drive_proto::VERSION);
        assert_eq!(v["store"]["reachable"], true);
        assert!(v["store"]["bytes"].is_u64());
        assert_eq!(v["agents"], json!([]));
        assert!(v["relay"].is_null(), "it has no endpoint: {v}");
        #[cfg(unix)]
        assert!(v["blob_free_bytes"].is_u64());
        assert_eq!(
            ask(&app, "/status?space=a&space=b").await.0,
            StatusCode::BAD_REQUEST
        );
        // The connection may still answer from cache after its path is lost.
        let db = dir.path().join("drive.db");
        std::fs::rename(&db, dir.path().join("moved.db")).unwrap();
        let (code, body) = ask(&app, "/status").await;
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["store"]["reachable"], false);
        assert!(v["store"]["bytes"].is_null());
        assert_eq!(ask(&app, "/health").await, (StatusCode::OK, b"ok".to_vec()));
    }

    #[tokio::test]
    async fn status_requires_the_catalog_sign_in() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("drive.db"))
            .await
            .unwrap();
        let rooms = Arc::new(Rooms::new(
            store,
            crate::auth::Auth::new(Some("http://127.0.0.1:0".into())),
        ));
        let app = routes(rooms, dir.path().to_owned());
        for url in ["/status", "/status?space=music"] {
            assert_eq!(ask(&app, url).await.0, StatusCode::UNAUTHORIZED);
        }
    }
}
