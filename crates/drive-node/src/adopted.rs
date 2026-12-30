//! The Drive tree as a logical path names it, adopted folders included
//! (docs/adopt.md): what the mount shows, for the app, `drive ls` and the
//! MCP tools, which do not mount.
//!
//! `GET /tree?space=&path=` lists a logical folder:
//!
//! - inside an adopted folder, the location's index at the mapped folder
//!   (one indexed query, as `/list`), each entry with where it is;
//! - elsewhere, the Drive tree's own entries with the adopted folders
//!   (and the folders on the way to them) added. An adopted folder hides
//!   a tree entry of the same name, as in the mount.
//!
//! `GET /tree/file?space=&path=` reads a file by its logical path: a tree
//! file from its blob, an adopted one through its location (`/fetch`).
//!
//! The adoptions come from the space's names, read once per version of
//! the space document (`catalog::names`); nothing walks an index.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use drive_files::adopt::{self, Adoption, Place};
use drive_files::tree;
use serde_json::{Value, json};
use tracing::field::Empty;

use crate::catalog::{Catalog, Names, Q, fail, hits, names, q};

/// A logical path made canonical (`""`: the top); `None` when it climbs.
fn logical(raw: &str) -> Option<String> {
    let parts: Vec<&str> = raw.split('/').filter(|p| !p.is_empty()).collect();
    if parts.iter().any(|p| *p == "." || *p == "..") {
        return None;
    }
    Some(parts.join("/"))
}

/// Where an adopted folder's bytes are: its device and location, the
/// path inside the location, and the real path on that device (as the
/// mount's `user.drive.where`).
fn where_of(n: &Names, a: &Adoption, loc_path: &str) -> Value {
    let loc = n.doc.locations.get(&a.location);
    let device = loc.map(|l| l.device.clone()).unwrap_or_default();
    let real = loc.map_or(String::new(), |l| {
        if loc_path.is_empty() {
            l.path.clone()
        } else {
            format!("{}/{loc_path}", l.path.trim_end_matches('/'))
        }
    });
    json!({
        "adopted_at": a.at,
        "location": a.location,
        "location_name": loc.map(|l| l.name.clone()).unwrap_or_default(),
        "device": device,
        "device_name": n.doc.devices.get(&device).cloned().unwrap_or_default(),
        "online": n.online.contains(&device),
        "path": loc_path,
        "real": real,
    })
}

/// `?space=&path=`: a logical folder of the Drive tree.
#[tracing::instrument(name = "drive.tree.list", skip_all, fields(
    tree.space = %q(&p, "space"),
    tree.place = Empty,
    tree.entries = Empty,
    tree.outcome = Empty,
))]
pub async fn list(State(c): State<Catalog>, Query(p): Q) -> Result<Json<Value>, StatusCode> {
    let span = tracing::Span::current();
    let r = list_inner(&c, &p).await;
    match &r {
        Ok(v) => {
            span.record("tree.place", v["place"].as_str().unwrap_or_default());
            span.record(
                "tree.entries",
                v["entries"].as_array().map_or(0, Vec::len) as u64,
            );
            span.record("tree.outcome", "listed");
        }
        Err(s) => {
            span.record("tree.outcome", s.as_u16() as u64);
        }
    }
    r.map(Json)
}

async fn list_inner(c: &Catalog, p: &HashMap<String, String>) -> Result<Value, StatusCode> {
    let space_id = q(p, "space");
    let path = logical(q(p, "path")).ok_or(StatusCode::BAD_REQUEST)?;
    let n = names(c, space_id).await;
    let all = &n.doc.adoptions;
    let place = adopt::place(all, &path);
    let loc_path = place.location_path();
    if let Place::Inside { adoption, .. } = place {
        let loc_path = loc_path.unwrap_or_default();
        if !loc_path.is_empty() {
            match c
                .rooms
                .store
                .entry(space_id, &adoption.location, &loc_path)
                .await
                .map_err(fail)?
            {
                Some(e) if e.dir => {}
                Some(_) => return Err(StatusCode::BAD_REQUEST),
                None => return Err(StatusCode::NOT_FOUND),
            }
        }
        let found = c
            .rooms
            .store
            .list_dir(space_id, &adoption.location, &loc_path)
            .await
            .map_err(fail)?;
        let entries: Vec<Value> = hits(c, space_id, found)
            .await
            .into_iter()
            .map(|h| {
                let name = h.found.name.clone();
                let mut v = serde_json::to_value(&h).unwrap_or_default();
                v["source"] = json!("adopted");
                v["logical"] = json!(adopt::join(&path, &name));
                v
            })
            .collect();
        return Ok(json!({
            "path": path,
            "place": "inside",
            "where": where_of(&n, adoption, &loc_path),
            "entries": entries,
        }));
    }
    let added = adopt::names_in(all, &path);
    let tree_rows = c
        .rooms
        .read(&drive_files::files_doc(space_id), |d| {
            match tree::resolve(d, &path) {
                Some(None) => Some(tree::children(d, None)),
                Some(Some(e)) if e.dir => Some(tree::children(d, Some(e.id))),
                _ => None,
            }
        })
        .await;
    if tree_rows.is_none() && added.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }
    let mut entries: Vec<Value> = tree_rows
        .unwrap_or_default()
        .into_iter()
        // An adopted folder hides a tree entry of the same name.
        .filter(|e| !added.iter().any(|(name, point)| *point && *name == e.name))
        .map(|e| {
            json!({
                "source": "tree",
                "name": e.name,
                "dir": e.dir,
                "size": e.size,
                "mtime": e.mtime,
                "hash": e.hash,
                "id": tree::id_string(e.id),
                "logical": adopt::join(&path, &e.name),
            })
        })
        .collect();
    for (name, point) in added {
        let at = adopt::join(&path, &name);
        if point {
            let Some(a) = all.iter().find(|a| a.at == at) else {
                continue;
            };
            entries.push(json!({
                "source": "adopted",
                "name": name,
                "dir": true,
                "logical": at,
                "where": where_of(&n, a, &a.sub),
            }));
        } else if !entries
            .iter()
            .any(|e| e["name"] == name.as_str() && e["dir"] == true)
        {
            // A folder that is there only on the way to adoptions.
            entries.push(json!({
                "source": "above",
                "name": name,
                "dir": true,
                "logical": at,
            }));
        }
    }
    entries.sort_by_key(|e| {
        (
            e["dir"] != true,
            e["name"].as_str().unwrap_or_default().to_lowercase(),
        )
    });
    Ok(json!({
        "path": path,
        "place": if matches!(place, Place::Above) { "above" } else { "tree" },
        "entries": entries,
    }))
}

/// `?space=&path=`: a file by its logical path. A tree file is its blob;
/// an adopted one is read through its location: the node's copy when it
/// is kept available, else its device, as `/fetch` does.
#[tracing::instrument(name = "drive.tree.file", skip_all, fields(
    tree.space = %q(&p, "space"),
    tree.place = Empty,
    tree.outcome = Empty,
))]
pub async fn file(
    State(c): State<Catalog>,
    Query(p): Q,
    headers: axum::http::HeaderMap,
) -> Response {
    let span = tracing::Span::current();
    let space_id = q(&p, "space").to_string();
    let Some(path) = logical(q(&p, "path")).filter(|x| !x.is_empty()) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let name = path.rsplit('/').next().unwrap_or("file").to_string();
    let mut query = HashMap::new();
    query.insert("name".to_string(), name);
    if crate::wants_inline(&p) {
        query.insert("inline".to_string(), "1".to_string());
    }
    let n = names(&c, &space_id).await;
    let place = adopt::place(&n.doc.adoptions, &path);
    let loc_path = place.location_path();
    if let Place::Inside { adoption, .. } = place {
        span.record("tree.place", "inside");
        let loc_path = loc_path.unwrap_or_default();
        let found = match c
            .rooms
            .store
            .entry(&space_id, &adoption.location, &loc_path)
            .await
        {
            Ok(Some(f)) if !f.dir => f,
            Ok(_) => {
                span.record("tree.outcome", "missing");
                return StatusCode::NOT_FOUND.into_response();
            }
            Err(e) => return fail(e).into_response(),
        };
        let key = (adoption.location.clone(), loc_path.clone());
        let kept = crate::catalog::kept(&c, &space_id, std::slice::from_ref(&key))
            .await
            .remove(&key)
            .filter(|a| a.size == found.size && a.mtime == found.mtime)
            .map(|a| a.hash);
        if let Some(hash) = kept {
            span.record("tree.outcome", "node_copy");
            return blob(&c, hash, query, headers).await;
        }
        span.record("tree.outcome", "fetched");
        query.insert("path".to_string(), loc_path);
        let location = adoption.location.clone();
        return crate::catalog::fetch(
            UrlPath((space_id, location)),
            State(c),
            Query(query),
            headers,
        )
        .await;
    }
    span.record("tree.place", "tree");
    let e = c
        .rooms
        .read(&drive_files::files_doc(&space_id), |d| {
            tree::resolve(d, &path).flatten()
        })
        .await;
    match e {
        Some(e) if !e.dir && !e.hash.is_empty() => {
            span.record("tree.outcome", "blob");
            // One a crash cut short here is not the file: the tree says how
            // long it is, and whoever has it whole sends it again.
            let short = matches!(c.blobs.size(&e.hash).await, Ok(Some(n)) if n < e.size);
            let kept = if short {
                StatusCode::SERVICE_UNAVAILABLE.into_response()
            } else {
                blob(&c, e.hash.clone(), query.clone(), headers.clone()).await
            };
            if !short && kept.status() != StatusCode::NOT_FOUND {
                return kept;
            }
            // Not in this node's blobs: the node holds the tree, not every
            // file's bytes (the rest stay on the devices that have them).
            let copy = from_working_copy(&c, &space_id, &path, &e.hash, &query, &headers).await;
            let failed = match copy {
                Some(Ok(answer)) => {
                    span.record("tree.outcome", "working_copy");
                    return answer;
                }
                Some(Err(failed)) => Some(failed),
                None => None,
            };
            // Not in a working copy, or not this version of it: whichever
            // device the registry says keeps it (a setlist, a session, a
            // chart).
            if from_keepers(&c, &e.hash, e.size).await {
                span.record("tree.outcome", "keeper");
                return blob(&c, e.hash, query, headers).await;
            }
            failed.unwrap_or(kept)
        }
        _ => {
            span.record("tree.outcome", "missing");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}

/// The biggest file the node keeps in its own blobs as it passes it on from
/// a device (a setlist, a song's chart, a session): a multitrack goes
/// through and is not kept, so the node's disk is not its library's.
const KEEP_UP_TO: u64 = 64 << 20;

/// Where a tree file's bytes are on a device: the working copy that holds
/// its folder (`folders`: each folder on the way to the file, outermost
/// first, with its tree id), as the location holding it and its path there.
/// The innermost working copy wins.
fn working_place(
    copies: &[drive_files::working::WorkingCopy],
    folders: &[(String, String)],
    path: &str,
) -> Option<(String, String)> {
    folders.iter().rev().find_map(|(folder, id)| {
        let w = copies.iter().find(|w| w.root == *id)?;
        let rel = path.strip_prefix(folder.as_str())?.trim_start_matches('/');
        let there = if w.sub.is_empty() {
            rel.to_string()
        } else {
            format!("{}/{rel}", w.sub.trim_end_matches('/'))
        };
        Some((w.location.clone(), there))
    })
}

/// The locations to ask for a working copy's file, the first being its own
/// and the rest the storage servers' mirrors of it (a computer that is off
/// leaves its files on them).
fn askable(locations: &[drive_files::space::Location], location: &str) -> Vec<String> {
    let mut out = vec![location.to_string()];
    out.extend(
        locations
            .iter()
            .filter(|l| l.mirror_of == location)
            .map(|l| l.id.clone()),
    );
    out
}

/// A tree file the node holds no bytes of, brought from the device whose
/// working copy it is (or a mirror of that), over iroh as any fetch is:
/// only the version the tree names (`hash`), as a copy may be behind it.
/// `None`: it is in no working copy. `Err`: no copy gave it, and why the
/// first one did not.
async fn from_working_copy(
    c: &Catalog,
    space_id: &str,
    path: &str,
    hash: &str,
    query: &HashMap<String, String>,
    headers: &axum::http::HeaderMap,
) -> Option<Result<Response, Response>> {
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let folders = c
        .rooms
        .read(&drive_files::files_doc(space_id), |d| {
            (1..parts.len())
                .filter_map(|n| {
                    let folder = parts[..n].join("/");
                    let id = tree::resolve(d, &folder)??.id;
                    Some((folder, tree::id_string(id)))
                })
                .collect::<Vec<_>>()
        })
        .await;
    let (copies, locations) = c
        .rooms
        .read(&drive_files::space_doc(space_id), |d| {
            (
                drive_files::working::working_copies(d),
                drive_files::space::locations(d),
            )
        })
        .await;
    let (location, there) = working_place(&copies, &folders, path)?;
    let name = query.get("name").cloned().unwrap_or_default();
    let inline = query.contains_key("inline");
    let mut failed = None;
    for location in askable(&locations, &location) {
        match crate::catalog::fetch_one(
            c,
            space_id,
            &location,
            &there,
            Some(hash),
            &name,
            inline,
            headers,
            crate::transfer::accepts_stream(headers, query),
            KEEP_UP_TO,
        )
        .await
        {
            Ok(r) => return Some(Ok(r)),
            Err(e) => failed = failed.or(Some((e, location))),
        }
    }
    failed.map(|(e, location)| Err(crate::catalog::fetch_failed(e, &location)))
}

/// Bring a small tree file from the devices that keep it into this node's
/// blobs, through whatever runs beside the node (the agent, which asks
/// them over iroh and checks the hash). `false`: nothing to ask, too big
/// to keep here, or no device has it now.
async fn from_keepers(c: &Catalog, hash: &str, size: u64) -> bool {
    if size > KEEP_UP_TO {
        return false;
    }
    let Some(source) = c.rooms.blob_source.get() else {
        return false;
    };
    let file = match source.get(hash).await {
        Ok(file) => file,
        Err(why) => {
            tracing::info!(blob.hash = %hash, blob.why = %why, "no device could give a tree file's bytes");
            return false;
        }
    };
    let kept = async {
        let bytes = tokio::fs::read(&file).await.map_err(|e| e.to_string())?;
        c.blobs
            .put_checked(hash, bytes)
            .await
            .map_err(|e| e.to_string())
    };
    match kept.await {
        Ok(()) => true,
        Err(why) => {
            tracing::warn!(blob.hash = %hash, blob.why = %why, "a tree file from a device could not be kept");
            false
        }
    }
}

async fn blob(
    c: &Catalog,
    hash: String,
    query: HashMap<String, String>,
    headers: axum::http::HeaderMap,
) -> Response {
    // A blob a sandbox guest put is in the sandbox's memory, not on disk.
    let store = match &c.rooms.sandbox {
        Some(sb) => sb
            .volatile_with(&hash)
            .await
            .unwrap_or_else(|| c.blobs.clone()),
        None => c.blobs.clone(),
    };
    match crate::get_blob_ranged(UrlPath(hash), Query(query), headers, State(store)).await {
        Ok(mut r) => {
            // The answer is by path, and a path's file changes (a blob by its hash never does):
            // never kept as immutable, or a page asking again after an edit is shown the old one.
            r.headers_mut().insert(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-cache"),
            );
            r
        }
        Err(s) => s.into_response(),
    }
}

#[cfg(test)]
mod tests;
