//! The answers of the content addresses (`/blobs/{hash}`,
//! `/sidecar/{key}/{kind}`): kept by the browser that asked and nothing on
//! the way, and `304` when it has the file already. Also who put a blob,
//! and whether an address needs a sign-in ([`crate::Options::signed_reads`]).

pub(crate) mod counted;

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::auth::{Principal, Recheck};
use crate::rooms::Rooms;
use crate::store::Store;
use crate::{Remote, auth, peer_addr, sandbox};

/// How a file read by its address is kept: by the browser that asked, not
/// by anything on the way, and asked about again each time ([`unchanged`]
/// answers `304` when it is the same).
pub(crate) const CACHED: &str = "private, no-cache";

/// The layer in front of the content addresses.
pub(crate) async fn layer(
    State((rooms, signed_reads)): State<(Arc<Rooms>, bool)>,
    peer: Remote,
    req: Request,
    next: Next,
) -> Response {
    let local = auth::is_local(peer_addr(&peer), req.headers());
    let bearer = auth::bearer(req.headers());
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        let hash = put_hash(&req);
        let res = next.run(req).await;
        if let (true, Some(hash)) = (res.status().is_success(), hash)
            && let Some(who) = rooms.auth.principal(bearer.as_deref(), local).await
        {
            note_put(&rooms.store, &hash, who.orgs.iter().map(String::as_str)).await;
        }
        return res;
    }
    let guest = req.extensions().get::<sandbox::Guest>().is_some();
    // This computer itself, whatever its token is worth by now: it opens its
    // own files after a week without a connection too.
    if guest || local {
        return unchanged(req, next).await;
    }
    if signed_reads {
        let who = rooms.auth.recheck(bearer.as_deref(), local).await;
        // An app told 401 may sign out: not said when nobody could be asked.
        let (status, why) = match who {
            Recheck::Still(who) => match belongs(&rooms, &who).await {
                Some(true) => return unchanged(req, next).await,
                Some(false) => (StatusCode::FORBIDDEN, "not a member of any org here"),
                None => (StatusCode::SERVICE_UNAVAILABLE, "Try again in a moment"),
            },
            Recheck::Refused => (StatusCode::UNAUTHORIZED, "Open it in Drive"),
            Recheck::Unknown => (StatusCode::SERVICE_UNAVAILABLE, "Try again in a moment"),
        };
        return (status, [(header::CACHE_CONTROL, "no-store")], why).into_response();
    }
    let kind = counted::Kind::of(req.uri().path(), req.headers());
    let res = unchanged(req, next).await;
    if res.status().is_success() || res.status() == StatusCode::NOT_MODIFIED {
        // Answered first: the issuer may take its time. Only so many at once
        // ask it; past them a read is counted as one not looked into.
        let Some(turn) = rooms.open_reads.turn() else {
            rooms.open_reads.skipped(kind);
            return res;
        };
        tokio::spawn(async move {
            let _turn = turn;
            let refused = match rooms.auth.recheck(bearer.as_deref(), local).await {
                Recheck::Still(who) => belongs(&rooms, &who).await == Some(false),
                Recheck::Refused => true,
                // Nobody could be asked.
                Recheck::Unknown => {
                    rooms.open_reads.skipped(kind);
                    return;
                }
            };
            if refused {
                rooms.open_reads.add(kind);
            }
        });
    }
    res
}

/// Whether this is somebody of an org this node keeps documents for
/// (anybody can have an account at the issuer). `None`: that cannot be said
/// now.
async fn belongs(rooms: &Rooms, who: &Principal) -> Option<bool> {
    if who.all || who.is_sandbox_guest() {
        return Some(true);
    }
    for org in &who.orgs {
        match rooms.store.keeps_org(org).await {
            Ok(true) => return Some(true),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(error = %e, "an org's documents could not be looked up");
                return None;
            }
        }
    }
    Some(false)
}

/// The hash a `PUT /blobs/{hash}` is for, as its handler reads it.
fn put_hash(req: &Request) -> Option<String> {
    let hash = (req.method() == Method::PUT)
        .then(|| req.uri().path().strip_prefix("/blobs/"))
        .flatten()?;
    Some(crate::path_segment(hash).ok()?.to_ascii_lowercase())
}

/// The answer, or `304` for a browser that has this very file already.
async fn unchanged(req: Request, next: Next) -> Response {
    let has = req.headers().get(header::IF_NONE_MATCH).cloned();
    let res = next.run(req).await;
    let same = |tag: &HeaderValue| {
        let (Some(has), Ok(tag)) = (has.as_ref().and_then(|h| h.to_str().ok()), tag.to_str())
        else {
            return false;
        };
        has.split(',')
            .any(|t| t.trim().trim_start_matches("W/") == tag)
    };
    if res.status() != StatusCode::OK || !res.headers().get(header::ETAG).is_some_and(same) {
        return res;
    }
    let mut not_modified = StatusCode::NOT_MODIFIED.into_response();
    for name in [header::ETAG, header::CACHE_CONTROL] {
        if let Some(v) = res.headers().get(&name) {
            not_modified.headers_mut().insert(name, v.clone());
        }
    }
    not_modified
}

/// Remember whose member put a blob here: nothing else says which org's it
/// is until a document names it.
pub(crate) async fn note_put(store: &Store, hash: &str, orgs: impl IntoIterator<Item = &str>) {
    for org in orgs.into_iter().filter(|org| !org.is_empty()) {
        if let Err(e) = store.note_blob_put(hash, org, drive_files::now_ms()).await {
            tracing::warn!(blob.hash = %hash, error = %e, "who put a blob could not be noted");
        }
    }
}
