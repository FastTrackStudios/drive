//! Media for apps on the web (docs/web.md): signed URLs a browser can hand
//! to `<audio>`, a Service Worker or a Web Worker without a token, and the
//! node's media store, the always-available tier (Studio's reference mixes
//! and track proxies) kept in S3 (R2) that the node reads and writes. Apps
//! never talk to the bucket: the node serves it, by range, on its own
//! origin (so a page under COOP/COEP needs no CORS or CORP from the
//! bucket).
//!
//! - `POST /media/sign?space=ORG` (a member of ORG), a JSON body
//!   `{"hash": H}` or `{"location": L, "path": P}`, optional `"ttl"`
//!   seconds (default an hour, at most a day): `{"url": "/m/TOKEN",
//!   "expires": SECS}`.
//! - `GET /m/{token}`: the bytes, `Range` honoured. A hash comes from the
//!   node's own blobs, else the media store; a file is fetched as
//!   `/fetch/{space}/{location}?path=` would (from wherever it is).
//! - `PUT /media/{hash}?space=ORG` (a member): the bytes into the media
//!   store, refused unless they hash to `hash`.
//!
//! The token is the target and its expiry, signed with HMAC-SHA256 under a
//! key that never leaves the node (`media-key` in its data folder, made
//! on first start, mode 600). A token is good on this node only.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use drive_files::blob::{BlobStore, valid_hash};
use ring::hmac;
use serde::{Deserialize, Serialize};

use crate::catalog::Catalog;

/// The longest a signed URL lives.
pub const MAX_TTL: u64 = 24 * 3600;
/// How long a signed URL lives when the caller does not say.
pub const DEFAULT_TTL: u64 = 3600;

/// What a signed URL reads.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "lowercase")]
pub enum Target {
    /// A blob, by its BLAKE3 hash.
    Blob { s: String, h: String },
    /// A file of a location, wherever its bytes are.
    File { s: String, l: String, p: String },
}

#[derive(Serialize, Deserialize)]
struct Claims {
    #[serde(flatten)]
    target: Target,
    /// Expiry, seconds since the epoch.
    e: u64,
}

/// The node's signing key.
#[derive(Clone)]
pub struct Signer(Arc<hmac::Key>);

impl Signer {
    pub(crate) fn review_key(&self) -> hmac::Key {
        let seed = hmac::sign(&self.0, b"drive/review/session/v1");
        hmac::Key::new(hmac::HMAC_SHA256, seed.as_ref())
    }
    pub fn from_secret(secret: &[u8]) -> Signer {
        Signer(Arc::new(hmac::Key::new(hmac::HMAC_SHA256, secret)))
    }

    /// The key kept in `data/media-key`, made (32 random bytes) when it is
    /// not there.
    pub fn at(data: &Path) -> std::io::Result<Signer> {
        let path = data.join("media-key");
        match std::fs::read(&path) {
            Ok(k) if k.len() >= 32 => return Ok(Signer::from_secret(&k)),
            Ok(_) => return Err(std::io::Error::other("media-key is shorter than 32 bytes")),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            Err(_) => {}
        }
        let mut k = [0u8; 32];
        ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut k)
            .map_err(|_| std::io::Error::other("no random source"))?;
        crate::write_atomic(&path, &k)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(Signer::from_secret(&k))
    }

    /// A token for `target`, good until `expires` (seconds since the epoch).
    pub fn sign(&self, target: &Target, expires: u64) -> String {
        let claims = Claims {
            target: target.clone(),
            e: expires,
        };
        let body = B64.encode(serde_json::to_vec(&claims).expect("claims serialize"));
        let tag = hmac::sign(&self.0, body.as_bytes());
        format!("{body}.{}", B64.encode(tag.as_ref()))
    }

    /// The target of a token signed here that has not expired at `now`.
    pub fn open(&self, token: &str, now: u64) -> Option<Target> {
        let (body, tag) = token.split_once('.')?;
        let tag = B64.decode(tag).ok()?;
        hmac::verify(&self.0, body.as_bytes(), &tag).ok()?;
        let claims: Claims = serde_json::from_slice(&B64.decode(body).ok()?).ok()?;
        (now < claims.e).then_some(claims.target)
    }
}

/// The media routes' state.
#[derive(Clone)]
pub struct Routes {
    pub signer: Signer,
    pub catalog: Catalog,
    /// The media store (S3/R2), if the node has one.
    pub store: Option<BlobStore>,
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Deserialize)]
pub struct SignRequest {
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    location: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    ttl: Option<u64>,
}

/// `POST /media/sign?space=ORG`: behind the catalog's guard, so the caller
/// is a member of ORG (or reads a project shared with it).
pub async fn sign(
    State(r): State<Routes>,
    Query(q): Query<HashMap<String, String>>,
    guest: crate::sandbox::MaybeGuest,
    axum::Json(req): axum::Json<SignRequest>,
) -> Response {
    let space = q.get("space").cloned().unwrap_or_default();
    if space.is_empty() {
        return (StatusCode::BAD_REQUEST, "?space= names the org").into_response();
    }
    // A sandbox guest has only the forked tree's blobs, and its own, signed.
    if guest.is_some() {
        let allowed = req.location.is_none()
            && req.path.is_none()
            && match (&r.catalog.rooms.sandbox, &req.hash) {
                (Some(sb), Some(h)) => sb.allows_hash(h),
                _ => false,
            };
        if !allowed {
            return (StatusCode::FORBIDDEN, "the demo signs only its own files").into_response();
        }
    }
    let target = match (req.hash, req.location, req.path) {
        (Some(h), None, None) if valid_hash(&h) => Target::Blob { s: space, h },
        (None, Some(l), Some(p)) if !l.is_empty() && !p.is_empty() => {
            Target::File { s: space, l, p }
        }
        _ => {
            return (StatusCode::BAD_REQUEST, "a hash, or a location and a path").into_response();
        }
    };
    let expires = now() + req.ttl.unwrap_or(DEFAULT_TTL).clamp(1, MAX_TTL);
    let token = r.signer.sign(&target, expires);
    axum::Json(serde_json::json!({ "url": format!("/m/{token}"), "expires": expires }))
        .into_response()
}

/// `GET /m/{token}`: open to anyone holding a live token.
pub async fn get(
    State(r): State<Routes>,
    UrlPath(token): UrlPath<String>,
    Query(q): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let Some(target) = r.signer.open(&token, now()) else {
        return (
            StatusCode::FORBIDDEN,
            "this link has expired or is not this node's",
        )
            .into_response();
    };
    // Only how the bytes are sent comes from the query, never what.
    let mut send: HashMap<String, String> = HashMap::new();
    for k in ["name", "inline", "cap"] {
        if let Some(v) = q.get(k) {
            send.insert(k.to_string(), v.clone());
        }
    }
    match target {
        Target::Blob { h, .. } => {
            let volatile = match &r.catalog.rooms.sandbox {
                Some(sb) => sb.volatile_with(&h).await,
                None => None,
            };
            let store = match (volatile, r.catalog.blobs.has(&h).await) {
                (Some(v), _) => v,
                (None, Ok(true)) => r.catalog.blobs.clone(),
                _ => match &r.store {
                    Some(s) => s.clone(),
                    None => return StatusCode::NOT_FOUND.into_response(),
                },
            };
            crate::get_blob_ranged(UrlPath(h), Query(send), headers, State(store))
                .await
                .unwrap_or_else(IntoResponse::into_response)
        }
        Target::File { s, l, p } => {
            send.insert("path".into(), p);
            crate::catalog::fetch(
                UrlPath((s, l)),
                State(r.catalog.clone()),
                Query(send),
                headers,
            )
            .await
        }
    }
}

/// `PUT /media/{hash}?space=ORG`: a member puts a blob in the media store.
pub async fn put(
    State(r): State<Routes>,
    UrlPath(hash): UrlPath<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if q.get("space").is_none_or(String::is_empty) {
        return (StatusCode::BAD_REQUEST, "?space= names the org").into_response();
    }
    let Some(store) = &r.store else {
        return (StatusCode::NOT_IMPLEMENTED, "this node has no media store").into_response();
    };
    let size = body.len();
    match store.put_checked(&hash, body.to_vec()).await {
        Ok(()) => {
            tracing::info!(media.hash = %hash, media.size = size, "a blob is in the media store");
            let org = q.get("space").map_or("", String::as_str);
            crate::reads::note_put(&r.catalog.rooms.store, &hash, [org]).await;
            (
                StatusCode::CREATED,
                axum::Json(serde_json::json!({ "hash": hash, "size": size })),
            )
                .into_response()
        }
        Err(drive_files::blob::Error::BadHash(_)) => StatusCode::BAD_REQUEST.into_response(),
        Err(drive_files::blob::Error::Corrupt(_)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            "the bytes do not match the hash",
        )
            .into_response(),
        Err(e) => {
            tracing::warn!(media.hash = %hash, error = %e, "the media store did not take a blob");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

#[cfg(test)]
#[path = "media_tests.rs"]
mod tests;
