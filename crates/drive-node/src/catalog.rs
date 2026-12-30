//! The node's view of every device's files: location indexes come in
//! (`PUT /index/{space}/{location}`), and anyone in the space can search
//! them, browse them, see each file's copies and the protection report,
//! whether or not the devices are on. `GET /fetch/…` brings one file's
//! bytes from its device, through that device's agent connection.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use drive_files::blob::BlobStore;
use drive_files::space;

use crate::rooms::{FetchError, Rooms};
use crate::store::Found;

#[derive(Clone)]
pub struct Catalog {
    pub rooms: Arc<Rooms>,
    pub blobs: BlobStore,
    /// Each space's names, as of a version of its document.
    pub names: NameCache,
    /// Each space's protection reports, as of its document and its rows.
    pub reports: ReportCache,
}

/// A space's names (locations, devices, storages, what the node keeps) by
/// space, with the version of the space document they were read from.
pub type NameCache = Arc<std::sync::Mutex<HashMap<String, (loro::Frontiers, Arc<DocNames>)>>>;

/// A space's protection reports (by space and how many short files each
/// lists), with the version of the space document and the generation of
/// its index rows they were worked out from: checking every file against
/// every policy is a scan of the whole space, done again only when one of
/// the two has moved. The lock lets one request work them out while the
/// others wait for its answer instead of scanning too.
#[derive(Clone, Default)]
pub struct ReportCache {
    done: Arc<std::sync::Mutex<HashMap<(String, usize), Reports>>>,
    working: Arc<tokio::sync::Mutex<()>>,
}

#[derive(Clone)]
struct Reports {
    version: loro::Frontiers,
    generation: u64,
    reports: Arc<Vec<drive_files::protect::Report>>,
}

pub(crate) type Q = Query<HashMap<String, String>>;

pub(crate) fn q<'a>(q: &'a HashMap<String, String>, k: &str) -> &'a str {
    q.get(k).map_or("", String::as_str)
}

pub(crate) fn fail(e: impl std::fmt::Display) -> StatusCode {
    tracing::warn!(error = %e, "a catalog query failed");
    StatusCode::INTERNAL_SERVER_ERROR
}

/// Forget a location's index (the location was removed).
pub async fn drop_index(
    UrlPath((space_id, location)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
) -> Result<StatusCode, StatusCode> {
    let _one = c.rooms.store.one_index().await;
    c.rooms
        .store
        .drop_index(&space_id, &location)
        .await
        .map_err(fail)?;
    release_indexes(&c, &space_id, &location, 0).await;
    tracing::info!(index.space = %space_id, index.location = %location, "an index was dropped");
    Ok(StatusCode::NO_CONTENT)
}

/// How many of a location's published indexes are kept: the newest, and the
/// one before it, which the registry names until the publisher has said the
/// new one's hash there.
const INDEXES_KEPT: usize = 2;

/// Let a location's replaced index blobs go: all but the newest `keep` and
/// the one the registry names. Each is up to a hundred MB and nothing else
/// refers to it; kept forever, they filled the disks they were on.
async fn release_indexes(c: &Catalog, space_id: &str, location: &str, keep: usize) {
    let store = &c.rooms.store;
    let noted = match store.index_blobs(space_id, location).await {
        Ok(noted) => noted,
        Err(e) => {
            tracing::warn!(index.location = %location, error = %e, "replaced indexes were not let go");
            return;
        }
    };
    if noted.len() <= keep {
        return;
    }
    let named = c
        .rooms
        .read(&drive_files::space_doc(space_id), |d| {
            space::locations(d)
                .into_iter()
                .find(|l| l.id == location)
                .map(|l| l.index)
        })
        .await;
    for hash in noted.into_iter().skip(keep) {
        if named.as_ref() == Some(&hash) {
            continue;
        }
        // The blob first: stopped in between, it is only asked for again.
        let gone = match c.blobs.delete(&hash).await {
            Ok(()) => store
                .forget_index_blob(space_id, location, &hash)
                .await
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        match gone {
            Ok(()) => {
                tracing::info!(index.location = %location, blob.hash = %hash, "a replaced index was let go")
            }
            Err(e) => {
                tracing::warn!(index.location = %location, blob.hash = %hash, error = %e, "a replaced index was not let go")
            }
        }
    }
}

/// Take a location's new index: kept as rows (for search) and as a blob (so
/// devices can browse it offline). The rows first: a node that fails at them
/// (they are most of the work) has kept no blob for the publisher's next try
/// to add another to.
pub async fn put_index(
    UrlPath((space_id, location)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    body: Bytes,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if let Err(e) = c.blobs.check_room() {
        tracing::warn!(index.location = %location, error = %e, "an index was refused");
        return Err(StatusCode::INSUFFICIENT_STORAGE);
    }
    let _one = c.rooms.store.one_index().await;
    let index = drive_files::index::decode(&body).ok_or(StatusCode::BAD_REQUEST)?;
    if index.location != location {
        return Err(StatusCode::BAD_REQUEST);
    }
    let store = &c.rooms.store;
    let n = store.put_index(&space_id, &index).await.map_err(fail)?;
    drop(index);
    let hash = drive_files::hash::of_bytes(&body);
    store
        .note_index_blob(&space_id, &location, &hash)
        .await
        .map_err(fail)?;
    c.blobs.put(body.to_vec()).await.map_err(fail)?;
    release_indexes(&c, &space_id, &location, INDEXES_KEPT).await;
    tracing::info!(index.space = %space_id, index.location = %location, index.entries = n, "an index came in");
    Ok(Json(serde_json::json!({ "hash": hash, "entries": n })))
}

/// A hit, with where it is, whether that device is on and how fresh its
/// location's index is (shared with each Drive's own search, drive#215).
pub(crate) use drive_files::search::Hit;

/// What the space document says of its locations, read once per version
/// of the document: every request names its hits from it.
pub use drive_files::search::DocNames;

pub(crate) struct Names {
    pub(crate) doc: Arc<DocNames>,
    pub(crate) online: Vec<String>,
}

/// The space's names: read from its document only when the document has
/// changed since the last read (under the rooms' lock, which every sync
/// shares, only the version is compared).
#[tracing::instrument(name = "drive.names", skip_all, fields(names.cached = tracing::field::Empty))]
pub(crate) async fn names(c: &Catalog, space_id: &str) -> Names {
    let cached = c.names.lock().expect("names").get(space_id).cloned();
    let (version, fresh) = c
        .rooms
        .read(&drive_files::space_doc(space_id), |d| {
            let v = d.oplog_frontiers();
            match &cached {
                Some((at, _)) if *at == v => (v, None),
                _ => (v, Some(DocNames::of(d))),
            }
        })
        .await;
    tracing::Span::current().record("names.cached", fresh.is_none());
    let doc = match (fresh, cached) {
        (Some(n), _) => {
            let n = Arc::new(n);
            c.names
                .lock()
                .expect("names")
                .insert(space_id.to_string(), (version, n.clone()));
            n
        }
        (None, Some((_, n))) => n,
        (None, None) => Arc::new(DocNames::default()),
    };
    Names {
        doc,
        online: c.rooms.agents_online(space_id).await,
    }
}

/// What of these `(location, path)` files is on the node, read in one
/// short look at the space's document. The names keep no copy of every
/// kept file: building that, under the rooms' lock every sync and fetch
/// shares, took over a second each time the document changed.
pub(crate) async fn kept(
    c: &Catalog,
    space_id: &str,
    files: &[(String, String)],
) -> HashMap<(String, String), drive_files::projects::Available> {
    if files.is_empty() {
        return HashMap::new();
    }
    c.rooms
        .read(&drive_files::space_doc(space_id), |d| {
            files
                .iter()
                .filter_map(|(l, p)| {
                    drive_files::projects::available_one(d, l, p)
                        .map(|a| ((l.clone(), p.clone()), a))
                })
                .collect()
        })
        .await
}

#[tracing::instrument(name = "drive.hits", skip_all, fields(hits.count = found.len()))]
pub(crate) async fn hits(c: &Catalog, space_id: &str, found: Vec<Found>) -> Vec<Hit> {
    let n = names(c, space_id).await;
    let keys = Hit::content_keys(&found);
    let counts = c
        .rooms
        .store
        .copy_counts(space_id, &keys)
        .await
        .unwrap_or_default();
    let wanted: Vec<(String, String)> = found
        .iter()
        .filter(|f| !f.dir)
        .map(|f| (f.location.clone(), f.path.clone()))
        .collect();
    let on_node = kept(c, space_id, &wanted).await;
    found
        .into_iter()
        .map(|f| {
            let loc = n.doc.locations.get(&f.location);
            let device = loc.map(|l| l.device.as_str()).unwrap_or_default();
            let extra = drive_files::search::Extra {
                copies: Hit::copies_of(&f, &counts),
                available: on_node
                    .get(&(f.location.clone(), f.path.clone()))
                    .filter(|a| a.size == f.size && a.mtime == f.mtime)
                    .map(|a| a.hash.clone()),
                online: n.online.iter().any(|d| d == device),
                // As the registry says it was built: the index the rows
                // here came from.
                index_built: loc.map_or(0, |l| l.built),
            };
            Hit::new(f, &n.doc, extra)
        })
        .collect()
}

/// A search's answer: its hits, and where it was answered.
fn answer(results: Vec<Hit>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "results": results,
        "source": drive_files::search::SOURCE_SERVER,
    }))
}

/// Answers `/search` in place of the server's own rows (drive#215): a
/// Drive whose server is not its space's hub answers from its own index
/// database, or asks a peer when it keeps no catalog. The answer is
/// `/search`'s JSON.
pub trait SearchSource: Send + Sync {
    fn search<'a>(
        &'a self,
        space: &'a str,
        ask: drive_files::search::Ask,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send + 'a>,
    >;
}

/// `/search` (GET and POST) answered by a [`SearchSource`].
pub(crate) fn search_routes<S: Clone + Send + Sync + 'static>(
    source: Arc<dyn SearchSource>,
) -> axum::routing::MethodRouter<S> {
    let post = source.clone();
    get(move |Query(p): Q| async move {
        let ask = drive_files::search::Ask::from_query(&p);
        source
            .search(q(&p, "space"), ask)
            .await
            .map(Json)
            .map_err(fail)
    })
    .post(move |Query(p): Q, Json(b): Json<SearchBody>| async move {
        let ask = drive_files::search::Ask {
            q: b.q,
            exts: b.exts,
            sampled: b.sampled,
            limit: Some(b.limit),
        };
        post.search(q(&p, "space"), ask)
            .await
            .map(Json)
            .map_err(fail)
    })
}

/// `?space=&q=&exts=&sampled=&limit=`: files and folders whose names hold
/// every word; with `exts` (`wav,aif`), only files with one of those
/// extensions; with `sampled` (hashes, comma-separated), only files with
/// one of those contents (what tags are on).
pub async fn search(
    State(c): State<Catalog>,
    Query(p): Q,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let space_id = q(&p, "space");
    let limit = q(&p, "limit").parse().unwrap_or(100);
    let exts: Vec<String> = q(&p, "exts").split(',').map(str::to_string).collect();
    let sampled: Vec<String> = q(&p, "sampled").split(',').map(str::to_string).collect();
    let found = c
        .rooms
        .store
        .search_with(space_id, q(&p, "q"), &exts, &sampled, limit)
        .await
        .map_err(fail)?;
    Ok(answer(hits(&c, space_id, found).await))
}

/// What a POST `/search?space=` asks for, as JSON: as the GET's query,
/// with the contents as a list, as many as a tag is on (a URL holding
/// them all would pass the request-line limit).
#[derive(serde::Deserialize)]
pub struct SearchBody {
    #[serde(default)]
    q: String,
    #[serde(default)]
    exts: Vec<String>,
    #[serde(default)]
    sampled: Vec<String>,
    #[serde(default = "default_limit")]
    limit: i64,
}

fn default_limit() -> i64 {
    100
}

/// POST `/search?space=` with a [`SearchBody`]: as [`search`].
pub async fn search_post(
    State(c): State<Catalog>,
    Query(p): Q,
    Json(b): Json<SearchBody>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let space_id = q(&p, "space");
    let found = c
        .rooms
        .store
        .search_with(space_id, &b.q, &b.exts, &b.sampled, b.limit)
        .await
        .map_err(fail)?;
    Ok(answer(hits(&c, space_id, found).await))
}

/// `?space=&location=&path=`: one folder of a location's index.
pub async fn list(
    State(c): State<Catalog>,
    Query(p): Q,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let space_id = q(&p, "space");
    let found = c
        .rooms
        .store
        .list_dir(space_id, q(&p, "location"), q(&p, "path"))
        .await
        .map_err(fail)?;
    Ok(Json(
        serde_json::json!({ "entries": hits(&c, space_id, found).await }),
    ))
}

/// `?space=&location=&path=&since=&limit=`: the newest files at or under a
/// path of a location's index (`""`: all of it), newest first, at most 200;
/// with `since` (ms), only those changed then or later. For the org's
/// members only: someone a project is shared with lists its folders
/// ([`list`]) and has no answer here.
pub async fn recent(
    State(c): State<Catalog>,
    Query(p): Q,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let space_id = q(&p, "space");
    let since = q(&p, "since").parse().unwrap_or(0);
    let limit: usize = q(&p, "limit").parse().unwrap_or(20).clamp(1, 200);
    let found = c
        .rooms
        .store
        .recent(space_id, q(&p, "location"), q(&p, "path"), since, limit)
        .await
        .map_err(fail)?;
    Ok(Json(
        serde_json::json!({ "entries": hits(&c, space_id, found).await }),
    ))
}

/// `?space=&sampled=&size=`: every location holding this content.
pub async fn copies(
    State(c): State<Catalog>,
    Query(p): Q,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let space_id = q(&p, "space");
    let size = q(&p, "size").parse().unwrap_or(0);
    let found = c
        .rooms
        .store
        .copies(space_id, q(&p, "sampled"), size)
        .await
        .map_err(fail)?;
    let (sites, locations) = c
        .rooms
        .read(&drive_files::space_doc(space_id), |d| {
            (space::sites(d), space::locations(d))
        })
        .await;
    let mut out = hits(&c, space_id, found).await;
    out.sort_by(|a, b| {
        (a.device_name.as_str(), a.found.path.as_str())
            .cmp(&(b.device_name.as_str(), b.found.path.as_str()))
    });
    let with_sites: Vec<serde_json::Value> = out
        .into_iter()
        .map(|h| {
            let holder = locations
                .iter()
                .find(|l| l.id == h.found.location)
                .map_or(h.device.clone(), |l| l.holder().to_string());
            let mut v = serde_json::to_value(&h).unwrap_or_default();
            v["site"] = sites.get(&holder).cloned().unwrap_or_default().into();
            v
        })
        .collect();
    Ok(Json(serde_json::json!({ "copies": with_sites })))
}

/// `?space=&limit=`: every policy checked against every indexed file.
pub async fn protection(
    State(c): State<Catalog>,
    Query(p): Q,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let space_id = q(&p, "space");
    let limit = q(&p, "limit").parse().unwrap_or(50);
    let reports = reports(&c, space_id, limit).await?;
    Ok(Json(serde_json::json!({ "reports": *reports })))
}

/// Every policy checked against every indexed file of a space, each
/// listing at most `limit` files short: from the cache while neither the
/// space document nor its rows have changed.
#[tracing::instrument(name = "drive.protection", skip_all, fields(protection.cached = tracing::field::Empty, protection.files = tracing::field::Empty))]
async fn reports(
    c: &Catalog,
    space_id: &str,
    limit: usize,
) -> Result<Arc<Vec<drive_files::protect::Report>>, StatusCode> {
    let key = (space_id.to_string(), limit.min(1000));
    let span = tracing::Span::current();
    let current = |version: &loro::Frontiers, generation: u64| {
        c.reports
            .done
            .lock()
            .expect("reports")
            .get(&key)
            .filter(|r| r.version == *version && r.generation == generation)
            .map(|r| r.reports.clone())
    };
    let version = c
        .rooms
        .read(&drive_files::space_doc(space_id), |d| d.oplog_frontiers())
        .await;
    if let Some(r) = current(&version, c.rooms.store.generation(space_id)) {
        span.record("protection.cached", true);
        return Ok(r);
    }
    let _working = c.reports.working.lock().await;
    // The generation before the rows: rows changed meanwhile make the
    // answer stale at once, never a stale answer kept as fresh.
    let generation = c.rooms.store.generation(space_id);
    let (version, policies, locations, sites) = c
        .rooms
        .read(&drive_files::space_doc(space_id), |d| {
            (
                d.oplog_frontiers(),
                space::policies(d),
                space::locations(d),
                space::sites(d),
            )
        })
        .await;
    // Someone else worked it out while this one waited.
    if let Some(r) = current(&version, generation) {
        span.record("protection.cached", true);
        return Ok(r);
    }
    span.record("protection.cached", false);
    let rows = c.rooms.store.files(space_id).await.map_err(fail)?;
    span.record("protection.files", rows.len());
    let reports = tokio::task::spawn_blocking(move || {
        drive_files::protect::check(&policies, &locations, &sites, &rows, key.1)
    })
    .await
    .map_err(fail)?;
    let reports = Arc::new(reports);
    c.reports.done.lock().expect("reports").insert(
        (space_id.to_string(), limit.min(1000)),
        Reports {
            version,
            generation,
            reports: reports.clone(),
        },
    );
    Ok(reports)
}

/// `?space=&policy=&limit=`: the files a policy finds short of copies, as
/// browsable hits, each with what it has (`kept`).
pub async fn at_risk(
    State(c): State<Catalog>,
    Query(p): Q,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let space_id = q(&p, "space");
    let limit: usize = q(&p, "limit").parse().unwrap_or(200).clamp(1, 1000);
    // Each policy is checked on its own, so one policy's report is the
    // same in the whole space's set.
    let reports = reports(&c, space_id, limit).await?;
    let mut found = Vec::new();
    let mut kept = Vec::new();
    for short in reports
        .iter()
        .filter(|r| q(&p, "policy").is_empty() || r.policy.id == q(&p, "policy"))
        .flat_map(|r| r.short.iter())
    {
        if let Some(f) = c
            .rooms
            .store
            .entry(space_id, &short.location, &short.path)
            .await
            .map_err(fail)?
        {
            found.push(f);
            kept.push(serde_json::to_value(&short.kept).unwrap_or_default());
        }
    }
    let out: Vec<serde_json::Value> = hits(&c, space_id, found)
        .await
        .into_iter()
        .zip(kept)
        .map(|(h, k)| {
            let mut v = serde_json::to_value(&h).unwrap_or_default();
            v["kept"] = k;
            v
        })
        .collect();
    Ok(Json(serde_json::json!({ "results": out })))
}

/// `?space=`: how many files and bytes of each extension, and in each
/// location, across every index.
pub async fn stats(
    State(c): State<Catalog>,
    Query(p): Q,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let space_id = q(&p, "space");
    let s = c.rooms.store.stats(space_id).await.map_err(fail)?;
    Ok(Json(
        serde_json::json!({ "files": s.files, "bytes": s.bytes, "exts": s.exts, "locations": s.locations }),
    ))
}

/// `?path=&name=`: one file from a location, brought from its device. A
/// mirror's file its device cannot give (offline, refused, no answer) is
/// brought from the location it mirrors, where the same file lives.
pub async fn fetch(
    UrlPath((space_id, location)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    Query(p): Q,
    headers: axum::http::HeaderMap,
) -> Response {
    let path = q(&p, "path");
    let name = match q(&p, "name") {
        "" => path.rsplit('/').next().unwrap_or("file").to_string(),
        n => n.to_string(),
    };
    let inline = crate::wants_inline(&p);
    let e = match fetch_one(
        &c,
        &space_id,
        &location,
        path,
        None,
        &name,
        inline,
        &headers,
        u64::MAX,
    )
    .await
    {
        Ok(r) => return r,
        Err(e) => e,
    };
    let original = match &e {
        FetchError::NoLocation => None,
        _ => mirrored(&c.rooms, &space_id, &location).await,
    };
    let Some(original) = original else {
        return fetch_failed(e, &location);
    };
    let why = fetch_why(&e);
    match fetch_one(
        &c,
        &space_id,
        &original,
        path,
        None,
        &name,
        inline,
        &headers,
        u64::MAX,
    )
    .await
    {
        Ok(r) => {
            tracing::info!(fetch.location = %location, fetch.from = %original, fetch.why = %why, "a mirror's file came from the location it mirrors");
            r
        }
        // The mirror's own answer says what went wrong first.
        Err(_) => fetch_failed(e, &location),
    }
}

/// The location `location` mirrors, if it is a mirror.
async fn mirrored(rooms: &Rooms, space: &str, location: &str) -> Option<String> {
    rooms
        .read(&drive_files::space_doc(space), |d| {
            drive_files::space::locations(d)
                .into_iter()
                .find(|l| l.id == location)
                .map(|l| l.mirror_of)
        })
        .await
        .filter(|m| !m.is_empty() && m != location)
}

fn fetch_why(e: &FetchError) -> String {
    match e {
        FetchError::NoLocation => "no such location".into(),
        FetchError::Offline(d) => format!("{d} is offline"),
        FetchError::Timeout => "no answer".into(),
        FetchError::Refused(why) | FetchError::Outdated(why) => why.clone(),
    }
}

/// One file of `location`, from its device: over iroh when it serves
/// files that way (docs/transfer.md), the ranges asked for streamed as they
/// come; else through the node's blobs. A file is kept in the node's blobs
/// as it streams only up to `keep_up_to` bytes (`u64::MAX`: always); a
/// bigger one is passed through and not kept. `want`: the hash of the only
/// version to answer with (`None`: the file as it is there now).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn fetch_one(
    c: &Catalog,
    space_id: &str,
    location: &str,
    path: &str,
    want: Option<&str>,
    name: &str,
    inline: bool,
    headers: &axum::http::HeaderMap,
    keep_up_to: u64,
) -> Result<Response, FetchError> {
    let query = || {
        let mut query = HashMap::new();
        query.insert("name".to_string(), name.to_string());
        if inline {
            query.insert("inline".to_string(), "1".to_string());
        }
        query
    };
    // A device with another version is as good as off: the wanted one is
    // somewhere else (a save still on its way to this device, or from it).
    let another = |hash: &str| want.is_some_and(|w| w != hash);
    if let Some(device) = crate::transfer::location_device(&c.rooms, space_id, location).await {
        let ask = drive_proto::Browse::ProvideLocation {
            location: location.to_string(),
            path: path.to_string(),
        };
        if let Some((got, src)) = crate::transfer::provide(&c.rooms, space_id, &device, ask).await?
        {
            if another(&got.hash) {
                return Err(FetchError::Offline(device));
            }
            if matches!(c.blobs.size(&got.hash).await, Ok(Some(n)) if n == got.size) {
                return Ok(
                    match crate::get_blob_ranged(
                        UrlPath(got.hash),
                        Query(query()),
                        headers.clone(),
                        State(c.blobs.clone()),
                    )
                    .await
                    {
                        Ok(r) => r,
                        Err(s) => s.into_response(),
                    },
                );
            }
            let Some(t) = c.rooms.transfer.get() else {
                return Ok(StatusCode::SERVICE_UNAVAILABLE.into_response());
            };
            let reply = crate::transfer::Reply {
                name: name.to_string(),
                cache: (got.size <= keep_up_to).then(|| c.blobs.clone()),
                inline,
            };
            return Ok(crate::transfer::respond(t, &got, src, headers, reply));
        }
    }
    let hash = c.rooms.fetch(space_id, location, path).await?;
    if another(&hash) {
        return Err(FetchError::Offline(location.to_string()));
    }
    Ok(
        match crate::get_blob_ranged(
            UrlPath(hash),
            Query(query()),
            headers.clone(),
            State(c.blobs.clone()),
        )
        .await
        {
            Ok(r) => r,
            Err(s) => s.into_response(),
        },
    )
}

pub(crate) fn fetch_failed(e: FetchError, location: &str) -> Response {
    match e {
        FetchError::NoLocation => (StatusCode::NOT_FOUND, "no such location").into_response(),
        FetchError::Offline(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "the device that has this file is offline",
        )
            .into_response(),
        FetchError::Timeout => {
            (StatusCode::GATEWAY_TIMEOUT, "its device did not answer").into_response()
        }
        FetchError::Refused(why) => {
            tracing::warn!(fetch.location = %location, fetch.why = %why, "a device refused a fetch");
            (StatusCode::NOT_FOUND, why).into_response()
        }
        FetchError::Outdated(why) => (StatusCode::NOT_IMPLEMENTED, why).into_response(),
    }
}

/// `?org=`: projects other orgs have shared with this one, with the org
/// that owns each.
pub async fn shared(
    State(c): State<Catalog>,
    Query(p): Q,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let to = q(&p, "org").to_string();
    let orgs: Vec<String> = c
        .rooms
        .store
        .ids()
        .await
        .map_err(fail)?
        .into_iter()
        .filter_map(|id| id.strip_suffix("/drive:space").map(str::to_string))
        .filter(|o| *o != to)
        .collect();
    let mut out = Vec::new();
    for org in orgs {
        let projects = c
            .rooms
            .read(
                &drive_files::space_doc(&org),
                drive_files::projects::projects,
            )
            .await;
        for pr in projects.into_iter().filter(|x| x.shared_with.contains(&to)) {
            out.push(serde_json::json!({ "org": org, "project": pr }));
        }
    }
    Ok(Json(serde_json::json!({ "shared": out })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_files::index::{IndexEntry, LocationIndex};
    use drive_files::space::{Location, Policy};

    fn location(id: &str, volume: &str) -> Location {
        Location {
            id: id.into(),
            name: id.into(),
            device: "pc".into(),
            path: format!("/{id}"),
            volume: volume.into(),
            storage: String::new(),
            mirror_of: String::new(),
            index: String::new(),
            files: 0,
            bytes: 0,
            built: 0,
        }
    }

    fn index(location: &str, files: &[(&str, &str)]) -> LocationIndex {
        LocationIndex {
            location: location.into(),
            root: String::new(),
            built: 1,
            entries: files
                .iter()
                .map(|(path, sampled)| IndexEntry {
                    path: (*path).into(),
                    dir: false,
                    size: 10,
                    mtime: 1,
                    sampled: (*sampled).into(),
                })
                .collect(),
        }
    }

    /// The reports checked afresh from every row, as before the cache.
    async fn slow(c: &Catalog, space_id: &str, limit: usize) -> serde_json::Value {
        let (policies, locations, sites) = c
            .rooms
            .read(&drive_files::space_doc(space_id), |d| {
                (space::policies(d), space::locations(d), space::sites(d))
            })
            .await;
        let rows = c.rooms.store.files(space_id).await.unwrap();
        serde_json::to_value(drive_files::protect::check(
            &policies, &locations, &sites, &rows, limit,
        ))
        .unwrap()
    }

    async fn assert_reports_match(c: &Catalog, space_id: &str) {
        let cached = reports(c, space_id, 50).await.unwrap();
        assert_eq!(
            serde_json::to_value(&*cached).unwrap(),
            slow(c, space_id, 50).await
        );
    }

    /// A hit says which of its files are on the node, read for those files
    /// alone (the names keep no table of every kept file).
    #[tokio::test]
    async fn kept_files_are_looked_up_for_the_files_asked() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("drive.db"))
            .await
            .unwrap();
        let rooms = Arc::new(Rooms::new(store, crate::auth::Auth::new(None)));
        let c = Catalog {
            rooms: rooms.clone(),
            blobs: drive_files::storage::StorageConfig::Fs {
                root: dir.path().join("blobs").to_string_lossy().into_owned(),
            }
            .blobs()
            .unwrap(),
            names: Default::default(),
            reports: Default::default(),
        };
        let kept_one = drive_files::projects::Available {
            hash: "H".into(),
            size: 7,
            mtime: 9,
        };
        rooms
            .edit(&drive_files::space_doc("home"), "t", |d| {
                drive_files::projects::set_available(d, "a", "Setlists/x.setlist", Some(&kept_one))
                    .unwrap();
            })
            .await
            .unwrap();
        let key = |l: &str, p: &str| (l.to_string(), p.to_string());
        let got = kept(
            &c,
            "home",
            &[
                key("a", "Setlists/x.setlist"),
                key("a", "Setlists/y.setlist"),
                key("b", "Setlists/x.setlist"),
            ],
        )
        .await;
        assert_eq!(got.len(), 1);
        let a = &got[&key("a", "Setlists/x.setlist")];
        assert_eq!((a.hash.as_str(), a.size, a.mtime), ("H", 7, 9));
        assert!(kept(&c, "home", &[]).await.is_empty());
    }

    #[tokio::test]
    async fn a_replaced_index_is_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("drive.db"))
            .await
            .unwrap();
        let rooms = Arc::new(Rooms::new(store, crate::auth::Auth::new(None)));
        let c = Catalog {
            rooms: rooms.clone(),
            blobs: drive_files::storage::StorageConfig::Fs {
                root: dir.path().join("blobs").to_string_lossy().into_owned(),
            }
            .blobs()
            .unwrap(),
            names: Default::default(),
            reports: Default::default(),
        };
        let doc = drive_files::space_doc("home");
        rooms
            .edit(&doc, "t", |d| {
                space::add_location(d, &location("work", "/")).unwrap()
            })
            .await
            .unwrap();
        // A file kept on the node, which no index has to do with.
        let file = c.blobs.put(b"a take".to_vec()).await.unwrap();
        let publish = |built: i64| {
            let c = c.clone();
            async move {
                let body = drive_files::index::encode(&drive_files::index::LocationIndex {
                    built,
                    ..index("work", &[("a.wav", "A")])
                });
                let at = UrlPath(("home".to_string(), "work".to_string()));
                let Json(v) = put_index(at, State(c), body.into()).await.unwrap();
                v["hash"].as_str().unwrap().to_string()
            }
        };
        let first = publish(1).await;
        rooms
            .edit(&doc, "t", |d| {
                space::set_index(d, "work", &first, 1, 1).unwrap()
            })
            .await
            .unwrap();
        // Sent again and again, the publisher never hearing back (so the
        // registry still names the first): the newest two and that one stay.
        let mut sent = Vec::new();
        for built in 2..7 {
            sent.push(publish(built).await);
        }
        let mut want = vec![file.clone(), first.clone()];
        want.extend(sent[3..].iter().cloned());
        want.sort();
        let kept = || async {
            let mut l = c.blobs.list().await.unwrap();
            l.sort();
            l
        };
        assert_eq!(kept().await, want);

        // The location goes: so do its indexes, and only those.
        let at = UrlPath(("home".to_string(), "work".to_string()));
        rooms
            .edit(&doc, "t", |d| space::remove_location(d, "work").unwrap())
            .await
            .unwrap();
        drop_index(at, State(c.clone())).await.unwrap();
        assert_eq!(kept().await, vec![file]);
    }

    #[tokio::test]
    async fn each_hit_counts_the_locations_holding_its_content() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("drive.db"))
            .await
            .unwrap();
        let rooms = Arc::new(Rooms::new(store, crate::auth::Auth::new(None)));
        let c = Catalog {
            rooms: rooms.clone(),
            blobs: drive_files::storage::StorageConfig::Fs {
                root: dir.path().join("blobs").to_string_lossy().into_owned(),
            }
            .blobs()
            .unwrap(),
            names: Default::default(),
            reports: Default::default(),
        };
        let store = &rooms.store;
        store
            .put_index(
                "home",
                &index("a", &[("x.wav", "hx"), ("y.wav", "hy"), ("n.wav", "")]),
            )
            .await
            .unwrap();
        store
            .put_index("home", &index("b", &[("x.wav", "hx"), ("x2.wav", "hx")]))
            .await
            .unwrap();
        store
            .put_index("other", &index("c", &[("y.wav", "hy")]))
            .await
            .unwrap();
        let found = store.search("home", "wav", &[], 100).await.unwrap();
        let copies: HashMap<(String, String), usize> = hits(&c, "home", found)
            .await
            .into_iter()
            .map(|h| ((h.found.location.clone(), h.found.path.clone()), h.copies))
            .collect();
        let at = |l: &str, p: &str| copies[&(l.to_string(), p.to_string())];
        assert_eq!(at("a", "x.wav"), 2);
        assert_eq!(at("b", "x2.wav"), 2);
        assert_eq!(at("a", "y.wav"), 1, "another space's copy does not count");
        assert_eq!(
            at("a", "n.wav"),
            1,
            "a file with no content hash is its own copy"
        );
    }

    #[tokio::test]
    async fn protection_follows_the_rows_and_the_document() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(&dir.path().join("drive.db"))
            .await
            .unwrap();
        let rooms = Arc::new(Rooms::new(store, crate::auth::Auth::new(None)));
        let blobs = drive_files::storage::StorageConfig::Fs {
            root: dir.path().join("blobs").to_string_lossy().into_owned(),
        }
        .blobs()
        .unwrap();
        let c = Catalog {
            rooms: rooms.clone(),
            blobs,
            names: Default::default(),
            reports: Default::default(),
        };
        let doc = drive_files::space_doc("home");
        rooms
            .edit(&doc, "t", |d| {
                space::add_location(d, &location("work", "/")).unwrap();
                space::add_location(d, &location("ext", "/mnt/ext")).unwrap();
                space::set_policy(
                    d,
                    &Policy {
                        id: "two".into(),
                        name: "two copies".into(),
                        scope: vec!["work".into()],
                        copies: 2,
                        media: 2,
                        offsite: 0,
                    },
                )
                .unwrap();
            })
            .await
            .unwrap();
        rooms
            .store
            .put_index("home", &index("work", &[("a.wav", "A"), ("b.wav", "B")]))
            .await
            .unwrap();
        assert_reports_match(&c, "home").await;
        assert_eq!(reports(&c, "home", 50).await.unwrap()[0].ok, 0);
        // Asked again with nothing changed: the same answer, not a new one.
        let first = reports(&c, "home", 50).await.unwrap();
        assert!(Arc::ptr_eq(&first, &reports(&c, "home", 50).await.unwrap()));

        // A copy comes in on another disk: a.wav is now kept.
        rooms
            .store
            .put_index("home", &index("ext", &[("backup/a.wav", "A")]))
            .await
            .unwrap();
        assert_reports_match(&c, "home").await;
        assert_eq!(reports(&c, "home", 50).await.unwrap()[0].ok, 1);

        // The policy changes in the document: asked for one copy, both are.
        rooms
            .edit(&doc, "t", |d| {
                space::set_policy(
                    d,
                    &Policy {
                        id: "two".into(),
                        name: "one copy".into(),
                        scope: vec!["work".into()],
                        copies: 1,
                        media: 1,
                        offsite: 0,
                    },
                )
                .unwrap();
            })
            .await
            .unwrap();
        assert_reports_match(&c, "home").await;
        assert_eq!(reports(&c, "home", 50).await.unwrap()[0].ok, 2);

        // The copy's location is dropped.
        rooms.store.drop_index("home", "ext").await.unwrap();
        assert_reports_match(&c, "home").await;
    }
}
