//! `drive-node`: an always-on Drive peer. It keeps every document it is
//! given (in Turso), passes live edits and presence between the peers that
//! have a document open, keeps blobs, serves apps' web builds, and serves
//! the sites agents build (`/sites/<space>/<id>/`).

pub mod adopted;
pub mod auth;
pub mod backup;
pub mod browse;
pub mod catalog;
mod holdings;
mod keeper;
pub mod media;
pub mod migrate;
mod reads;
pub mod rooms;
pub mod rules;
pub mod sandbox;
pub mod server;
pub mod share;
pub mod sidecars;
pub mod sites;
mod status;
pub mod store;
pub mod transfer;
pub mod zipstream;

#[cfg(test)]
mod shared_tests;

#[cfg(test)]
mod sync_tests;

#[cfg(test)]
mod members_tests;

#[cfg(test)]
mod org_tests;
#[cfg(test)]
mod reads_tests;

pub mod telemetry;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use drive_files::blob::BlobStore;
use drive_files::storage::StorageConfig;
use tower_http::services::{ServeDir, ServeFile};

use rooms::Rooms;

/// How a node runs beyond its data and apps.
#[derive(Clone, Default)]
pub struct Options {
    /// The org apps use when they have not picked one; also the org that
    /// documents from before org-scoped ids are moved into.
    pub org: Option<String>,
    /// Spaces from before orgs that move into an org of another name
    /// (`cody` → `codywright`).
    pub space_org: Vec<(String, String)>,
    /// The auth server (`https://auth.fasttrackstudio.app`): who people
    /// are and which orgs they are in. None: the node is open.
    pub issuer: Option<String>,
    /// Where daily backups also go (the R2 bucket, Starcommand).
    pub backup_to: Option<StorageConfig>,
    /// The media store: the always-available tier (apps' proxies and
    /// shared media) in S3/R2, served by the node (media.rs, docs/web.md).
    pub media: Option<StorageConfig>,
    /// More paths the node's routes are served under, as they are under an
    /// app's `<prefix>/api` (`/studio/api`): a proxy in front that sends
    /// one prefix, unchanged, to a node that serves no app (docs/web.md).
    pub api_at: Vec<String>,
    /// Make missing sidecars of the files the node keeps in the background
    /// (on by default; `--no-backfill` turns it off).
    pub no_backfill: bool,
    /// A file's content address is read by people signed in only
    /// (`--signed-reads`); otherwise such reads are answered and counted
    /// (`GET /status`, `open_reads`).
    pub signed_reads: bool,
    /// How the node's iroh endpoint reaches devices (docs/transfer.md):
    /// its relays (`--relay`; default ours, then n0's), or none at all
    /// (`--iroh-local`); `--no-iroh` runs none and fetches every file the
    /// old way.
    pub iroh: drive_transfer::Settings,
    pub no_iroh: bool,
    /// Who answers `/search` (drive#215): None, the server's own rows; a
    /// Drive running a server that is not its space's hub answers from
    /// its own index database instead.
    pub search: Option<Arc<dyn catalog::SearchSource>>,
    /// Told the server's document rooms once they are open (drive#215
    /// phase 3): the Drive running this server shares them with its peers
    /// over iroh, so the node path and the peer path are the same rooms.
    pub on_rooms: Option<OnRooms>,
    /// A sandbox session (sandbox.rs, docs/sandbox.md): a public space
    /// that is a volatile fork of one setlist, reset on a clock. Off
    /// unless a file names it (`--sandbox FILE`).
    pub sandbox: Option<sandbox::Config>,
    /// Where the node gets a file's bytes it does not hold (see
    /// [`rooms::BlobSource`]): filled in later by whoever runs beside it
    /// (the agent, in one process).
    pub blobs_from: Option<rooms::BlobSourceCell>,
}

/// See [`Options::on_rooms`].
pub type OnRooms = Arc<dyn Fn(Arc<drive_sync::Rooms>) + Send + Sync>;

type Remote = Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>;

/// Write a file whole or not at all: into a temporary file beside it,
/// synced, then renamed over it, so a crash or a reader never sees it
/// truncated or half-written.
pub(crate) fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(std::path::Path::new("."));
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let written = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return written;
    }
    // The rename itself survives a crash once the folder is synced.
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

fn peer_addr(p: &Remote) -> Option<std::net::SocketAddr> {
    p.as_ref().map(|e| e.0.0)
}

/// `/orgs`: the orgs this person is in (the issuer says; without one, every
/// org the node keeps), the one to open by default, and how to sign in.
async fn orgs(
    State((rooms, default)): State<(Arc<Rooms>, String)>,
    headers: axum::http::HeaderMap,
    peer: Remote,
) -> axum::Json<serde_json::Value> {
    let local = auth::is_local(peer_addr(&peer), &headers);
    let who = rooms
        .auth
        .principal(auth::bearer(&headers).as_deref(), local)
        .await;
    let sign_in = rooms
        .auth
        .issuer
        .as_ref()
        .map(|i| serde_json::json!({ "issuer": i, "client_id": "drive" }));
    let Some(who) = who else {
        // Signed out, and told when this node has a sandbox the apps may open.
        let sandbox = rooms
            .sandbox
            .as_ref()
            .filter(|sb| sb.on())
            .map(|sb| sb.space());
        return axum::Json(
            serde_json::json!({ "signed_in": false, "auth": sign_in, "orgs": [], "default": "", "sandbox": sandbox }),
        );
    };
    // A sandbox guest: not signed in, and told which space is the sandbox's.
    if who.is_sandbox_guest() {
        let space = who.orgs.first().cloned().unwrap_or_default();
        return axum::Json(serde_json::json!({
            "signed_in": false, "auth": sign_in, "orgs": [space], "default": space, "sandbox": space,
        }));
    }
    let mut orgs = if who.all {
        every_org(&rooms).await
    } else {
        who.orgs.clone()
    };
    if who.all && !default.is_empty() {
        orgs.push(default.clone());
    }
    orgs.sort();
    orgs.dedup();
    let default = if orgs.contains(&default) {
        default
    } else {
        orgs.first().cloned().unwrap_or_default()
    };
    axum::Json(
        // `meets`: a share link's holder may come into the link's songs (`/sync`).
        serde_json::json!({ "signed_in": true, "who": if who.all { "" } else { &who.who }, "auth": sign_in, "default": default, "orgs": orgs, "meets": true }),
    )
}

/// `/orgs/{org}/members`: who is in an org, as the issuer says (account,
/// email, name, picture, role), for that org's own signed-in members. A
/// node without an issuer knows no people: the list is empty.
async fn members(
    State((rooms, _)): State<(Arc<Rooms>, String)>,
    UrlPath(org): UrlPath<String>,
    headers: axum::http::HeaderMap,
    peer: Remote,
) -> axum::response::Response {
    let local = auth::is_local(peer_addr(&peer), &headers);
    let token = auth::bearer(&headers);
    let Some(who) = rooms.auth.principal(token.as_deref(), local).await else {
        return (StatusCode::UNAUTHORIZED, "sign in").into_response();
    };
    if !who.member_of(&org) {
        tracing::warn!(auth.outcome = "denied", auth.who = %who.who, req.org = %org, "an org's members asked for by someone outside it");
        return (StatusCode::FORBIDDEN, "not one of your orgs").into_response();
    }
    // This computer itself, unsigned: nobody to ask the issuer as.
    if who.all && token.is_none() {
        return axum::Json(serde_json::json!({ "org": org, "members": [] })).into_response();
    }
    match rooms.auth.members(token.as_deref(), &org).await {
        Ok(m) => axum::Json(serde_json::json!({ "org": org, "members": m })).into_response(),
        Err(why) => {
            tracing::warn!(req.org = %org, auth.why = %why, "the issuer did not list an org's members");
            (StatusCode::BAD_GATEWAY, "the issuer did not answer").into_response()
        }
    }
}

/// Every org the node keeps documents for.
async fn every_org(rooms: &Rooms) -> Vec<String> {
    rooms
        .store
        .ids()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|id| drive_proto::org_of(&id).map(str::to_string))
        .filter(|o| !o.is_empty())
        .collect()
}

/// The org an HTTP request is about: the one its path names (`/fetch/`,
/// `/index/` and `/browse/` handlers read that one), else `?space=` /
/// `?org=`. Every guard asks here. Duplicate or conflicting `space`/`org`,
/// in the query or between it and the path, are refused, so middleware and
/// handlers can never disagree on which org a request targets.
pub(crate) fn org_of_request(uri: &axum::http::Uri) -> Result<Option<String>, StatusCode> {
    // The query is read by the handlers' own reader, every pair of it, and
    // `space` or `org` may be named once, in any spelling: a second one, or
    // one that only looks like it (`sp%61ce`, `Space`), is refused.
    let axum::extract::Query(pairs) =
        axum::extract::Query::<Vec<(String, String)>>::try_from_uri(uri)
            .map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut found: Option<(String, String)> = None;
    for (key, value) in pairs {
        let lower = key.to_ascii_lowercase();
        if lower == "space" || lower == "org" {
            if found.is_some() || key != lower {
                return Err(StatusCode::BAD_REQUEST);
            }
            found = Some((lower, value));
        }
    }
    let path = uri.path();
    // Named in the path, as its handler reads it (`Path`: a `+` is a plus):
    // the query may say the same, and nothing else.
    let mut parts = path.trim_start_matches('/').split('/');
    if matches!(
        parts.next(),
        Some("index" | "fetch" | "browse" | "links" | "review" | "reviews")
    ) {
        let named = parts.next().map(path_segment).transpose()?;
        return match (&named, found) {
            (Some(a), Some((_, b))) if *a != b => Err(StatusCode::BAD_REQUEST),
            _ => Ok(named),
        };
    }
    let expected = if path == "/shared" {
        Some("org")
    } else if matches!(
        path,
        "/search"
            | "/list"
            | "/recent"
            | "/tree"
            | "/tree/file"
            | "/copies"
            | "/protection"
            | "/at-risk"
            | "/only-on"
            | "/stats"
    ) {
        Some("space")
    } else {
        None
    };
    if let Some(want) = expected {
        return match found {
            Some((k, v)) if k == want && !v.is_empty() => Ok(Some(v)),
            _ => Err(StatusCode::BAD_REQUEST),
        };
    }
    if let Some((k, v)) = found {
        // Sidecar routes read `space`; reject mismatched `org=`.
        if path.starts_with("/sidecar/") && k != "space" {
            return Err(StatusCode::BAD_REQUEST);
        }
        return Ok(Some(v));
    }
    Ok(None)
}

/// A segment of a request's path as the handlers' `Path` reads it: percent
/// signs decoded, a `+` left alone, and nothing that is not UTF-8.
pub(crate) fn path_segment(s: &str) -> Result<String, StatusCode> {
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if let [b'%', hi, lo, ..] = b[i..]
            && let (Some(hi), Some(lo)) = (hex(hi), hex(lo))
        {
            out.push(hi << 4 | lo);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| StatusCode::BAD_REQUEST)
}

/// Lists of files as they travel: a folder of ten thousand is 4 MB of
/// JSON and a tenth of that packed.
fn packed() -> tower_http::compression::CompressionLayer {
    tower_http::compression::CompressionLayer::new()
}

/// Every catalog request: signed in, and about an org (or a project
/// shared with one) the person is in.
async fn guard(
    State(rooms): State<Arc<Rooms>>,
    peer: Remote,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let local = auth::is_local(peer_addr(&peer), req.headers());
    let Some(who) = rooms
        .auth
        .principal(auth::bearer(req.headers()).as_deref(), local)
        .await
    else {
        return (StatusCode::UNAUTHORIZED, "sign in").into_response();
    };
    // Unscoped write/mutation endpoints (blobs, sidecar cache, PDF edits)
    // still require membership in at least one org on this node.
    if !who.all
        && who.orgs.is_empty()
        && (req.uri().path() == "/status"
            || (req.method() != axum::http::Method::GET
                && req.method() != axum::http::Method::HEAD))
    {
        return (StatusCode::FORBIDDEN, "not a member of any org").into_response();
    }
    // Writing a blob needs a sign-in (and org membership above); reading
    // one needs nothing.
    let blob = req.uri().path().starts_with("/blobs/");
    if blob {
        return next.run(req).await;
    }
    let org = match org_of_request(req.uri()) {
        Ok(o) => o,
        Err(status) => return (status, "invalid org parameter").into_response(),
    };
    if let Some(org) = org
        && !who.member_of(&org)
        && !shared_file_read(&rooms, &who, &org, req.method().clone(), req.uri().clone()).await
    {
        tracing::warn!(auth.outcome = "denied", auth.who = %who.who, req.org = %org, "a request about an org the person is not in");
        return (StatusCode::FORBIDDEN, "not one of your orgs").into_response();
    }
    next.run(req).await
}

/// A request of someone outside the org that is a read of files they may
/// see through a project ([`Rooms::may_read_file`]): a folder of a part
/// (`/list`), one of its files (`/fetch`), or a sidecar of one. Nothing
/// else of the org (its search, stats, newest files, other locations).
async fn shared_file_read(
    rooms: &Rooms,
    who: &auth::Principal,
    org: &str,
    method: axum::http::Method,
    uri: axum::http::Uri,
) -> bool {
    if method != axum::http::Method::GET && method != axum::http::Method::HEAD {
        return false;
    }
    let query = query_map(&uri);
    let get = |k: &str| query.get(k).map(String::as_str).unwrap_or("");
    let path = uri.path();
    let location = if path == "/list" || path.starts_with("/sidecar/") {
        get("location").to_string()
    } else if let Some(rest) = path.strip_prefix("/fetch/") {
        rest.split('/')
            .nth(1)
            .and_then(|s| path_segment(s).ok())
            .unwrap_or_default()
    } else {
        return false;
    };
    rooms.may_read_file(who, org, &location, get("path")).await
}

/// A request's query, by the parser the handlers read it with: a check on
/// anything else could be about another request than the one answered.
fn query_map(uri: &axum::http::Uri) -> std::collections::HashMap<String, String> {
    axum::extract::Query::try_from_uri(uri)
        .map(|axum::extract::Query(q)| q)
        .unwrap_or_default()
}

async fn guard_writes(
    State(rooms): State<Arc<Rooms>>,
    peer: Remote,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if req.method() == axum::http::Method::GET || req.method() == axum::http::Method::HEAD {
        return next.run(req).await;
    }
    guard(State(rooms), peer, req, next).await
}

/// Sidecar requests: a plain read by content key is open (like a blob);
/// one that names a space or asks the node to generate a sidecar (`name`
/// or `hash` without `make=0`), and every write or purge, goes through
/// [`guard`].
async fn guard_sidecars(
    State(rooms): State<Arc<Rooms>>,
    peer: Remote,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let read = req.method() == axum::http::Method::GET || req.method() == axum::http::Method::HEAD;
    let names_space = match org_of_request(req.uri()) {
        Ok(Some(_)) => true,
        Ok(None) => false,
        Err(status) => return (status, "invalid org parameter").into_response(),
    };
    let q = query_map(req.uri());
    let asks_make = q.get("make").map(String::as_str) != Some("0")
        && (q.contains_key("name") || q.contains_key("hash"));
    let stats = req.uri().path() == "/sidecars/stats";
    if read && !names_space && !asks_make && !stats {
        return next.run(req).await;
    }
    guard(State(rooms), peer, req, next).await
}

/// The node's routes: `/sync` (the websocket), `/health`, and each app's
/// web build under its prefix (`""` for the root). An app under a prefix
/// reaches the node under `<prefix>/api` as well (drive-dioxus `mount`),
/// so a site can hand the node that one path.
pub async fn router(data: &Path, apps: Vec<(String, PathBuf)>, opts: Options) -> Router {
    build(data, apps, opts).await.0
}

/// [`router`], and the rooms behind it (saved once more when a node stops,
/// [`server::run`]).
pub(crate) async fn build(
    data: &Path,
    apps: Vec<(String, PathBuf)>,
    opts: Options,
) -> (Router, Arc<Rooms>) {
    std::fs::create_dir_all(data).expect("the data folder can be made");
    let store = store::Store::open(&data.join("drive.db"))
        .await
        .expect("the document store opens");
    // Documents from before org-scoped ids: back up, then rename them.
    if let Some(org) = &opts.org {
        // Ids only: `list` reads every snapshot's length.
        let old = store
            .ids()
            .await
            .map(|ids| ids.iter().any(|id| !id.contains('/')))
            .unwrap_or(false);
        if old {
            backup::write(&store, &data.join("backups"), 14, None)
                .await
                .expect("a backup before renaming documents");
            match migrate::to_org_ids(&store, org, &opts.space_org).await {
                Ok(n) => {
                    tracing::info!(migrate.docs = n, migrate.org = %org, "documents now name their org")
                }
                Err(e) => {
                    tracing::error!(error = %e, "renaming documents failed; the backup before it is in data/backups")
                }
            }
        }
    }
    // The issuer's signing keys are kept with the data, so sign-ins are
    // checked after a restart with the issuer unreachable (docs/auth.md).
    if opts.signed_reads && opts.issuer.is_none() {
        tracing::warn!("--signed-reads does nothing on a node without an issuer: everybody reads");
    }
    let auth = auth::Auth::keys_at(opts.issuer.clone(), data.join("issuer-keys.json"));
    // The sandbox's space must be nobody's: its documents live in memory
    // only, and a stored one of the same space would be hidden by them.
    let persisted = match &opts.sandbox {
        Some(_) => store.ids().await.unwrap_or_default(),
        None => Vec::new(),
    };
    // A sandbox that can't start is off, and the node runs on without it: a
    // demo's mistake must never take the org's own server down with it.
    let sandbox = opts.sandbox.as_ref().and_then(|cfg| {
        let made = sandbox::Sandbox::refuse_if_persisted(cfg, &persisted).and_then(|()| sandbox::Sandbox::new(cfg.clone(), data));
        match made {
            Ok(sb) => {
                if opts.issuer.is_none() {
                    tracing::warn!("a sandbox on a node with no issuer: every request is already a member of everything");
                }
                auth.allow_guest(sb.clone());
                Some(sb)
            }
            Err(why) => {
                tracing::error!(sandbox.error = %why, "the sandbox is off: the node runs without it");
                None
            }
        }
    });
    let mut node_rooms = Rooms::with_sandbox(store, auth, sandbox.clone());
    if let Some(cell) = &opts.blobs_from {
        node_rooms.blob_source = cell.clone();
    }
    let rooms = Arc::new(node_rooms);
    if let Some(tell) = &opts.on_rooms {
        tell(rooms.sync.clone());
    }
    if !opts.no_iroh {
        match transfer::Transfer::start(data, &opts.iroh).await {
            Ok(t) => {
                let _ = rooms.transfer.set(Arc::new(t));
                let r = rooms.clone();
                tokio::spawn(async move {
                    for id in r.store.ids().await.unwrap_or_default() {
                        if let Some(space) = id.strip_suffix("/drive:space") {
                            transfer::publish(&r, space).await;
                        }
                    }
                });
            }
            Err(e) => {
                tracing::warn!(error = %e, "no iroh endpoint: files come from devices the old way")
            }
        }
    }
    tokio::spawn(rooms.clone().flush_loop());
    tokio::spawn(backup::daily(
        rooms.clone(),
        data.join("backups"),
        opts.backup_to.clone(),
    ));
    // File rules over each org's Drive tree (docs/rules.md).
    tokio::spawn(rules::run_loop(rooms.clone(), data.to_path_buf()));
    let default_org = opts.org.clone().unwrap_or_default();
    // The node is a storage too: blobs on its disk, over HTTP.
    let blobs = StorageConfig::Fs {
        root: data.join("blobs").to_string_lossy().into_owned(),
    }
    .blobs()
    .expect("the node's blob folder opens")
    .keeping_room(data);
    tokio::spawn(keeper::run_loop(
        rooms.clone(),
        blobs.clone(),
        data.to_path_buf(),
    ));

    if let Some(sb) = &sandbox {
        sb.start(rooms.clone(), blobs.clone()).await;
    }
    blobs
        .sweep_unfinished(std::time::Duration::from_secs(24 * 3600))
        .await;
    // What the registry says is here, against what is.
    tokio::spawn(holdings::daily(rooms.clone(), blobs.clone()));
    let catalog = catalog::Catalog {
        rooms: rooms.clone(),
        blobs: blobs.clone(),
        names: Default::default(),
        reports: Default::default(),
    };
    let sidecar_store = Arc::new(
        sidecars::Sidecars::open(data, blobs.clone(), data.join("blobs"))
            .await
            .expect("the sidecar store opens"),
    );
    tokio::spawn(sidecars::flush_loop(sidecar_store.clone()));
    if !opts.no_backfill {
        tokio::spawn(sidecars::backfill(
            sidecar_store.clone(),
            rooms.clone(),
            std::time::Duration::from_secs(120),
            50,
        ));
    }
    let browse_routes = browse::Routes {
        rooms: rooms.clone(),
        sc: sidecar_store.clone(),
        seen: Arc::new(
            browse::Seen::open(data)
                .await
                .expect("the browse cache opens"),
        ),
        quiet: browse::Quiet::default(),
    };
    let signer = media::Signer::at(data).expect("the media key can be read or made");
    let reviews = share::album::Store::new(data, signer.review_key());
    let media_routes = media::Routes {
        signer,
        catalog: catalog.clone(),
        store: opts.media.as_ref().map(|m| {
            tracing::info!(media.store = %m.public(), "media store");
            m.blobs().expect("the media store opens")
        }),
    };
    let previews = share::preview::Previews {
        catalog: catalog.clone(),
        sc: sidecar_store.clone(),
    };
    let sidecar_routes = sidecars::Routes {
        sc: sidecar_store,
        rooms: rooms.clone(),
    };
    let api = Router::new()
        .route("/sync", get(sync))
        .route("/health", get(|| async { "ok" }))
        .with_state(rooms.clone())
        .merge(status::routes(rooms.clone(), data.to_owned()))
        // The sandbox session's clock, for the apps' banner and the timer.
        .merge(
            Router::new()
                .route("/sandbox/status", get(sandbox::status))
                .route("/sandbox/reset", axum::routing::post(sandbox::reset))
                .with_state(rooms.clone()),
        )
        // A page's own spans, on to the collector this node exports to
        // (telemetry::relay): off unless the node has one.
        .merge(
            Router::new()
                .route("/otlp/v1/traces", axum::routing::post(telemetry::relay))
                .layer(axum::middleware::from_fn_with_state(
                    rooms.clone(),
                    guard_writes,
                ))
                .layer(axum::extract::DefaultBodyLimit::max(1 << 20)),
        )
        .merge(
            Router::new()
                .route("/orgs", get(orgs))
                .route("/orgs/{org}/members", get(members))
                .with_state((rooms.clone(), default_org)),
        )
        .merge(
            Router::new()
                .route(
                    "/index/{space}/{location}",
                    axum::routing::put(catalog::put_index).delete(catalog::drop_index),
                )
                .route(
                    "/search",
                    match opts.search.clone() {
                        Some(source) => catalog::search_routes(source),
                        None => get(catalog::search).post(catalog::search_post),
                    }
                    .layer(packed()),
                )
                .route("/list", get(catalog::list).layer(packed()))
                .route("/recent", get(catalog::recent).layer(packed()))
                // The Drive tree with its adopted folders (docs/adopt.md).
                .route("/tree", get(adopted::list).layer(packed()))
                .route("/tree/file", get(adopted::file))
                .route("/copies", get(catalog::copies))
                .route("/protection", get(catalog::protection))
                .route("/at-risk", get(catalog::at_risk).layer(packed()))
                .route("/stats", get(catalog::stats))
                .route("/shared", get(catalog::shared))
                .route("/only-on", get(share::only_on))
                .route("/fetch/{space}/{location}", get(catalog::fetch))
                .layer(axum::middleware::from_fn_with_state(rooms.clone(), guard))
                // `PUT /index` reads a location's whole index into memory
                // (`Bytes`), and an index of a few million files runs to a
                // few hundred MB; the search body is a small JSON.
                .layer(axum::extract::DefaultBodyLimit::max(512 << 20))
                .with_state(catalog.clone()),
        )
        // Media for web apps (media.rs): signing and the media store are a
        // member's; a signed URL carries its own permission.
        .merge(
            Router::new()
                .route("/media/sign", axum::routing::post(media::sign))
                .route("/media/{hash}", axum::routing::put(media::put))
                .layer(axum::middleware::from_fn_with_state(rooms.clone(), guard))
                // A proxy is tens of MB; a long reference mix in WAV, more.
                .layer(axum::extract::DefaultBodyLimit::max(1 << 30))
                .with_state(media_routes.clone()),
        )
        .merge(
            Router::new()
                .route("/m/{token}", get(media::get))
                .with_state(media_routes),
        )
        // Every computer's disks, live and read-only (docs/browse.md):
        // members of the device's own org only.
        .merge(
            Router::new()
                .route("/browse/{space}/{device}/roots", get(browse::roots))
                .route("/browse/{space}/{device}/list", get(browse::list))
                .route("/browse/{space}/{device}/file", get(browse::file))
                .route(
                    "/browse/{space}/{device}/sidecar/{kind}",
                    get(browse::sidecar),
                )
                .route(
                    "/browse/{space}/{device}/index",
                    axum::routing::post(browse::index),
                )
                .route(
                    "/browse/{space}/{device}/index-home",
                    axum::routing::post(browse::index_home),
                )
                .route(
                    "/browse/{space}/{device}/keep",
                    axum::routing::post(browse::keep),
                )
                .layer(axum::middleware::from_fn_with_state(
                    rooms.clone(),
                    browse::guard,
                ))
                .with_state(browse_routes),
        )
        // Links carry their own permission: the token, and the password
        // where there is one.
        .merge(link_routes(catalog.clone(), previews))
        .merge(
            share::album::members()
                .layer(axum::middleware::from_fn_with_state(rooms.clone(), guard))
                .merge(share::album::guests())
                .layer(axum::Extension(reviews))
                .layer(axum::middleware::map_response(share::album::answer))
                .with_state(catalog.clone()),
        )
        // The org's side of its links, and what was said on them.
        .merge(
            Router::new()
                .route(
                    "/links/{space}",
                    get(share::out::list).post(share::out::make),
                )
                .route(
                    "/links/{space}/{token}",
                    axum::routing::post(share::out::change).delete(share::out::take_back),
                )
                .route(
                    "/links/{space}/{token}/version",
                    axum::routing::post(share::out::version),
                )
                .route("/review/{space}/{project}", get(share::notes::project))
                .layer(axum::middleware::from_fn_with_state(rooms.clone(), guard))
                .layer(axum::extract::DefaultBodyLimit::max(LINK_BODY_MAX))
                .with_state(catalog.clone()),
        )
        // Built sites: public, like share links, and sandboxed: they are on
        // the node's origin, so they run in an opaque one (sites::isolate).
        .merge(
            Router::new()
                .route("/sites/{space}/{id}", get(sites::root))
                .route("/sites/{space}/{id}/", get(sites::index))
                .route("/sites/{space}/{id}/{*path}", get(sites::file))
                .layer(axum::middleware::map_response(sites::isolate))
                .with_state(catalog),
        )
        // Sidecars: reading one by its content key needs nothing (as a
        // blob); asking a device to make one, and every write, is a
        // member's.
        .merge(
            Router::new()
                .route(
                    "/sidecar/{key}/{kind}",
                    get(sidecars::get).put(sidecars::put),
                )
                .route("/sidecars/missing", axum::routing::post(sidecars::missing))
                .route("/sidecars/miss", axum::routing::post(sidecars::miss))
                .route("/sidecars/stats", get(sidecars::stats))
                .route("/sidecars/purge", axum::routing::post(sidecars::purge))
                .layer(axum::middleware::from_fn_with_state(
                    rooms.clone(),
                    guard_sidecars,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    (rooms.clone(), opts.signed_reads),
                    reads::layer,
                ))
                // A sidecar `PUT` is read whole (`Bytes`): thumbnails,
                // waveforms, previews and text extracts, tens of MB at most.
                .layer(axum::extract::DefaultBodyLimit::max(64 << 20))
                .with_state(sidecar_routes),
        )
        .merge(
            blob_routes(PDF_EDITS_MAX)
                .layer(axum::middleware::from_fn_with_state(
                    rooms.clone(),
                    guard_writes,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    (rooms.clone(), opts.signed_reads),
                    reads::layer,
                ))
                .layer(axum::middleware::from_fn_with_state(
                    rooms.clone(),
                    sandbox::blobs_gate,
                ))
                .with_state(blobs),
        )
        // The outermost layer: a request with no sign-in, while the
        // sandbox is on, is a guest's (sandbox::gate).
        .layer(axum::middleware::from_fn_with_state(
            rooms.clone(),
            sandbox::gate,
        ));
    (mount(api, apps, &opts.api_at), rooms)
}

/// The most a request about a link says: a note, a password, a name.
const LINK_BODY_MAX: usize = 64 << 10;

/// What a link's holder reaches (`/s/{space}/{token}`, share.rs): its page,
/// its files and what they look and sound like, and what is said on them.
fn link_routes(catalog: catalog::Catalog, previews: share::preview::Previews) -> Router {
    use axum::routing::post;
    use share::{notes, preview};
    let files = Router::new()
        .route("/s/{space}/{token}", get(share::page))
        .route("/s/{space}/{token}/unlock", post(share::unlock))
        .route("/s/{space}/{token}/data", get(share::poll))
        .route("/s/{space}/{token}/file", get(share::file))
        .route("/s/{space}/{token}/ready", get(share::ready))
        .route("/s/{space}/{token}/zip", get(share::zip))
        .route("/s/{space}/{token}/grant", get(share::grant))
        .route(
            "/s/{space}/{token}/comments",
            get(notes::comments).post(notes::comment),
        )
        .route("/s/{space}/{token}/comments/edit", post(notes::edit))
        .route("/s/{space}/{token}/comments/delete", post(notes::delete))
        .route("/s/{space}/{token}/comments/done", post(notes::done))
        .route("/s/{space}/{token}/review", post(notes::review))
        .with_state(catalog);
    let looks = Router::new()
        .route("/s/{space}/{token}/peaks", get(preview::peaks))
        .route("/s/{space}/{token}/thumb", get(preview::thumb))
        .route("/s/{space}/{token}/pages", get(preview::pages))
        .route("/s/{space}/{token}/page", get(preview::page))
        .with_state(previews);
    files
        .merge(looks)
        .layer(axum::extract::DefaultBodyLimit::max(LINK_BODY_MAX))
}

/// The node's routes with each app mounted: its web build under its
/// prefix, and the node's own routes again under `<prefix>/api`.
fn mount(api: Router, apps: Vec<(String, PathBuf)>, api_at: &[String]) -> Router {
    let mut app = api.clone();
    for at in api_at {
        let at = at.trim_end_matches('/');
        let prefixed = apps
            .iter()
            .any(|(p, _)| format!("{}/api", p.trim_end_matches('/')) == at);
        if !at.is_empty() && !prefixed {
            app = app.nest(at, api.clone());
            tracing::info!(api.at = %at, "the node's routes, also under a prefix");
        }
    }
    // Longest prefixes first, so "/" does not swallow "/canvas".
    let mut apps = apps;
    apps.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
    for (prefix, dir) in apps {
        let prefix = prefix.trim_end_matches('/').to_string();
        if !prefix.is_empty() {
            app = app.nest(&format!("{prefix}/api"), api.clone());
        }
        let index = dir.join("index.html");
        // Each file is sent as the `.br`/`.zst`/`.gz` made beside it at
        // deploy when the browser takes that encoding (the app's wasm is a
        // quarter of its size in brotli).
        let serve = ServeDir::new(&dir)
            .precompressed_br()
            .precompressed_zstd()
            .precompressed_gzip()
            .fallback(
                ServeFile::new(index)
                    .precompressed_br()
                    .precompressed_gzip(),
            );
        // Only the app's own files: the node's routes keep their headers.
        let serve = Router::new()
            .fallback_service(serve)
            .layer(axum::middleware::from_fn(app_caching));
        if prefix.is_empty() {
            app = app.fallback_service(serve);
        } else {
            app = app.nest_service(&prefix, serve);
        }
        tracing::info!(app.prefix = %prefix, app.dir = %dir.display(), "serving app");
    }
    app.layer(axum::middleware::from_fn(telemetry::requests))
}

/// How an app's files are cached. Its built files (`…/assets/…`) are named
/// for their content, so a browser keeps them for good; a page is asked
/// for again every time, so a new build is seen at once. A missing built
/// file is a 404, never the page: a page from an older build asking for
/// its old files must fail plainly, not run HTML as its code.
async fn app_caching(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::http::{HeaderValue, StatusCode, header};
    let asset = req.uri().path().contains("/assets/");
    let mut res = next.run(req).await;
    let html = res
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("text/html"));
    if asset && html {
        return StatusCode::NOT_FOUND.into_response();
    }
    if res.status().is_success() {
        let cache = if asset {
            Some("public, max-age=31536000, immutable")
        } else if html {
            Some("no-cache")
        } else {
            None
        };
        if let Some(c) = cache {
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static(c));
        }
    }
    res
}

async fn sync(
    ws: WebSocketUpgrade,
    State(rooms): State<Arc<Rooms>>,
    headers: axum::http::HeaderMap,
    peer: Remote,
    slot: Option<axum::Extension<Arc<sandbox::Slot>>>,
) -> impl IntoResponse {
    let local = auth::is_local(peer_addr(&peer), &headers);
    let slot = slot.map(|s| s.0);
    // A browser that may be a sandbox guest sends small messages.
    let most = match slot {
        Some(_) => sandbox::GUEST_MAX_MESSAGE,
        None => drive_proto::MAX_MESSAGE,
    };
    ws.max_message_size(most)
        .max_frame_size(most)
        .on_upgrade(move |socket: WebSocket| rooms::serve_with(rooms, socket, local, slot))
}

/// [`get_blob`] answering a `Range: bytes=…` request with just those bytes
/// (`206`), so a player can seek in a video or a long recording. A range
/// is read from the store as it is (blobs are checked as they are kept),
/// a few MiB at a time: seeking in a 2 GB recording reads what is played,
/// not the whole blob each time.
pub(crate) async fn get_blob_ranged(
    path: UrlPath<String>,
    query: axum::extract::Query<std::collections::HashMap<String, String>>,
    headers: axum::http::HeaderMap,
    blobs: State<BlobStore>,
) -> Result<axum::response::Response, StatusCode> {
    let tag = format!("\"{}\"", path.0);
    let Some(range) = requested_range(&headers, &tag) else {
        return Ok(with_validator(get_blob(path, query, blobs).await?, &tag));
    };
    let UrlPath(hash) = path;
    let State(blobs) = blobs;
    let len = match blobs.size(&hash).await {
        Ok(Some(n)) => n,
        Ok(None) => return Err(StatusCode::NOT_FOUND),
        Err(_) => return Err(StatusCode::BAD_REQUEST),
    };
    let Some((start, end)) = byte_range(range, len) else {
        let mut r = axum::response::Response::new(axum::body::Body::empty());
        *r.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
        if let Ok(v) = axum::http::HeaderValue::from_str(&format!("bytes */{len}")) {
            r.headers_mut().insert("content-range", v);
        }
        return Ok(with_validator(r, &tag));
    };
    let stream = futures::stream::unfold(start, move |pos| {
        let blobs = blobs.clone();
        let hash = hash.clone();
        async move {
            if pos > end {
                return None;
            }
            let to = (pos + PIECE).min(end + 1);
            match blobs.read_range(&hash, pos, to).await {
                Ok(b) if !b.is_empty() => Some((Ok(b), to)),
                Ok(_) => Some((Err(std::io::Error::other("the blob got shorter")), end + 1)),
                Err(e) => Some((Err(std::io::Error::other(e.to_string())), end + 1)),
            }
        }
    });
    let mut r = axum::response::Response::new(axum::body::Body::from_stream(stream));
    *r.status_mut() = StatusCode::PARTIAL_CONTENT;
    let h = r.headers_mut();
    if let Ok(v) = axum::http::HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")) {
        h.insert("content-range", v);
    }
    if let Ok(v) = axum::http::HeaderValue::from_str(&(end - start + 1).to_string()) {
        h.insert("content-length", v);
    }
    h.insert(
        "cache-control",
        axum::http::HeaderValue::from_static(reads::CACHED),
    );
    match query.0.get("name") {
        Some(name) => file_headers(h, name, wants_inline(&query.0)),
        None => nameless(h),
    }
    Ok(with_validator(r, &tag))
}

/// Whether a request asks to see a file in place (`?inline=1`).
pub(crate) fn wants_inline(q: &std::collections::HashMap<String, String>) -> bool {
    q.get("inline").is_some_and(|v| v == "1" || v == "true")
}

/// Whether a type may be shown in place: one that runs nothing (a PDF,
/// an image other than SVG, audio, video, plain text). HTML, SVG, scripts
/// and everything unknown are always downloads.
pub(crate) fn shows_inline(mime: &str) -> bool {
    matches!(mime, "application/pdf" | "text/plain")
        || (mime.starts_with("image/") && mime != "image/svg+xml")
        || mime.starts_with("audio/")
        || mime.starts_with("video/")
}

/// The headers of a file served by name: its type, and a download unless
/// `inline` asks to show it in place and its type runs nothing
/// ([`shows_inline`]). Never sniffed, and sandboxed (an HTML file never
/// runs as a page of the node), except a PDF shown in place: the
/// browser's own viewer refuses a sandboxed one, and it runs nothing
/// against this origin.
pub(crate) fn file_headers(h: &mut axum::http::HeaderMap, name: &str, inline: bool) {
    use axum::http::HeaderValue;
    let safe: String = name
        .chars()
        .filter(|c| !matches!(c, '"' | '\\' | '\r' | '\n'))
        .collect();
    let mime = drive_files::tree::mime_of(&safe);
    let ctype = if mime == "text/plain" {
        "text/plain; charset=utf-8"
    } else {
        mime
    };
    h.insert("content-type", HeaderValue::from_static(ctype));
    let show = inline && shows_inline(mime);
    // An ASCII name for every browser, the real one (RFC 6266) beside it.
    let ascii: String = safe
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let utf8: String = safe
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    let how = if show { "inline" } else { "attachment" };
    if let Ok(v) = HeaderValue::from_str(&format!(
        "{how}; filename=\"{ascii}\"; filename*=UTF-8''{utf8}"
    )) {
        h.insert("content-disposition", v);
    }
    if !(show && mime == "application/pdf") {
        h.insert(
            "content-security-policy",
            HeaderValue::from_static("sandbox"),
        );
    }
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
}

/// A blob asked for by hash alone: whatever it holds never runs as a page
/// of the node.
fn nameless(h: &mut axum::http::HeaderMap) {
    h.insert(
        "content-security-policy",
        axum::http::HeaderValue::from_static("sandbox"),
    );
}

// If-Range requires a strong match. We don't advertise a last-modified
// time, so a date, weak validator or malformed field means start over.
fn requested_range<'a>(headers: &'a axum::http::HeaderMap, tag: &str) -> Option<&'a str> {
    if headers
        .get("if-range")
        .is_some_and(|v| v.as_bytes() != tag.as_bytes())
    {
        return None;
    }
    headers.get("range")?.to_str().ok()
}

fn with_validator(mut r: axum::response::Response, tag: &str) -> axum::response::Response {
    if let Ok(v) = axum::http::HeaderValue::from_str(tag) {
        r.headers_mut().insert("etag", v);
    }
    r.headers_mut().insert(
        "accept-ranges",
        axum::http::HeaderValue::from_static("bytes"),
    );
    r
}

/// The first range of a `Range` header (`bytes=0-99`, `bytes=100-`,
/// `bytes=-500`) over `len` bytes, as inclusive offsets; `None` when it
/// cannot be served.
pub(crate) fn byte_range(header: &str, len: u64) -> Option<(u64, u64)> {
    let spec = header
        .trim()
        .strip_prefix("bytes=")?
        .split(',')
        .next()?
        .trim();
    let (a, b) = spec.split_once('-')?;
    if len == 0 {
        return None;
    }
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: u64 = n.parse().ok()?;
            if n == 0 {
                return None;
            }
            (len.saturating_sub(n), len - 1)
        }
        (a, "") => (a.parse().ok()?, len - 1),
        (a, b) => (a.parse().ok()?, b.parse::<u64>().ok()?.min(len - 1)),
    };
    (start <= end && start < len).then_some((start, end))
}

/// Page edits to a PDF blob (rotate, delete, move: `drive_view::PageEdit`s
/// as JSON), made here with pdfcraft; the edited file is kept as a new blob
/// and its hash and size are the answer. The file's entry is the app's to
/// point at it, as after an upload.
async fn edit_pdf(
    UrlPath(hash): UrlPath<String>,
    State(blobs): State<BlobStore>,
    axum::Json(edits): axum::Json<Vec<drive_view::PageEdit>>,
) -> axum::response::Response {
    let bytes = match blobs.get(&hash).await {
        Ok(b) => b,
        Err(drive_files::blob::Error::BadHash(_)) => {
            return StatusCode::BAD_REQUEST.into_response();
        }
        Err(_) => return StatusCode::NOT_FOUND.into_response(),
    };
    let n = edits.len();
    let edited = tokio::task::spawn_blocking(move || drive_view::edit::apply(bytes, &edits)).await;
    let out = match edited {
        Ok(Ok(out)) => out,
        Ok(Err(why)) => {
            tracing::warn!(pdf.hash = %hash, pdf.edits = n, pdf.why = %why, "a PDF edit was refused");
            return (StatusCode::UNPROCESSABLE_ENTITY, why).into_response();
        }
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    let size = out.len();
    match blobs.put(out).await {
        Ok(new) => axum::Json(serde_json::json!({ "hash": new, "size": size })).into_response(),
        Err(e) => {
            tracing::warn!(pdf.hash = %hash, error = %e, "an edited PDF could not be stored");
            StatusCode::INSUFFICIENT_STORAGE.into_response()
        }
    }
}

/// How much of a blob is read from the store at once when it is sent.
const PIECE: u64 = 4 << 20;

/// A blob's bytes (checked against its hash on the way out); `?name=`
/// makes it a download of that name. Sent as it is read, a piece at a time
/// (drive#218: a 10 GB video was read whole into memory first), and hashed
/// as it goes: its last piece is held back until the hash checks out, so a
/// blob that no longer matches never arrives whole (the body breaks off).
pub(crate) async fn get_blob(
    UrlPath(hash): UrlPath<String>,
    axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, String>>,
    State(blobs): State<BlobStore>,
) -> Result<axum::response::Response, StatusCode> {
    let size = match blobs.size(&hash).await {
        Ok(Some(n)) => n,
        Ok(None) => return Err(StatusCode::NOT_FOUND),
        Err(drive_files::blob::Error::BadHash(_)) => return Err(StatusCode::BAD_REQUEST),
        Err(_) => return Err(StatusCode::NOT_FOUND),
    };
    let mut resp = axum::response::Response::new(axum::body::Body::from_stream(checked_pieces(
        blobs, hash, size,
    )));
    let h = resp.headers_mut();
    if let Ok(v) = axum::http::HeaderValue::from_str(&size.to_string()) {
        h.insert("content-length", v);
    }
    let _ = h.insert(
        "cache-control",
        axum::http::HeaderValue::from_static(reads::CACHED),
    );
    match q.get("name") {
        Some(name) => file_headers(h, name, wants_inline(&q)),
        None => nameless(h),
    }
    Ok(resp)
}

/// Blob `hash` (`size` bytes) as a stream of [`PIECE`]s, hashed as they
/// are read; the last one is an error instead when the whole is not the
/// hash's.
pub(crate) fn checked_pieces(
    blobs: BlobStore,
    hash: String,
    size: u64,
) -> impl futures::Stream<Item = Result<axum::body::Bytes, std::io::Error>> {
    futures::stream::unfold(Some((0u64, blake3::Hasher::new())), move |state| {
        let blobs = blobs.clone();
        let hash = hash.clone();
        async move {
            let (pos, mut hasher) = state?;
            if pos >= size {
                return None;
            }
            let to = (pos + PIECE).min(size);
            let piece = match blobs.read_range(&hash, pos, to).await {
                Ok(b) if !b.is_empty() => b,
                Ok(_) => return Some((Err(std::io::Error::other("the blob got shorter")), None)),
                Err(e) => return Some((Err(std::io::Error::other(e.to_string())), None)),
            };
            hasher.update(&piece);
            let pos = pos + piece.len() as u64;
            if pos >= size && hasher.finalize().to_hex().as_str() != hash {
                tracing::warn!(blob.hash = %hash, "a stored blob no longer matches its hash");
                return Some((
                    Err(std::io::Error::other("the blob no longer matches its hash")),
                    None,
                ));
            }
            Some((Ok(piece), Some((pos, hasher))))
        }
    })
}

/// The most a PDF edit list (`POST /pdf/edit/{hash}`, JSON read whole)
/// may be: page numbers and moves, so a few KB in practice.
const PDF_EDITS_MAX: usize = 1 << 20;

/// The blob routes, before the sign-in guard. `PUT /blobs/{hash}` has no
/// body limit, and none would apply: [`put_blob`] takes the raw body,
/// which axum's `DefaultBodyLimit` does not cap (it only limits extractors
/// that read the body whole), and streams it to disk checked against its
/// hash, so a multi-gigabyte video goes up in one request (drive#258).
/// `edits_max` bounds the PDF edit list, which is read whole.
fn blob_routes(edits_max: usize) -> Router<BlobStore> {
    Router::new()
        .route(
            "/blobs/{hash}",
            get(get_blob_ranged).head(head_blob).put(put_blob),
        )
        .route(
            "/pdf/edit/{hash}",
            axum::routing::post(edit_pdf).layer(axum::extract::DefaultBodyLimit::max(edits_max)),
        )
}

/// Whether a blob is kept, and how long it is here: a device holding the
/// whole file sees from that when this one was cut short.
async fn head_blob(
    UrlPath(hash): UrlPath<String>,
    State(blobs): State<BlobStore>,
) -> Result<[(axum::http::HeaderName, String); 1], StatusCode> {
    match blobs.size(&hash).await {
        Ok(Some(len)) => Ok([(axum::http::header::CONTENT_LENGTH, len.to_string())]),
        Ok(None) => Err(StatusCode::NOT_FOUND),
        Err(_) => Err(StatusCode::BAD_REQUEST),
    }
}

/// Keep a blob; refused unless the bytes match the hash in the path.
/// Written as it arrives (drive#218), so a big file never sits in memory
/// whole; it becomes the blob only once its hash checks out.
async fn put_blob(
    UrlPath(hash): UrlPath<String>,
    State(blobs): State<BlobStore>,
    body: axum::body::Body,
) -> StatusCode {
    let put = match put_streamed(&blobs, &hash, body).await {
        Ok(r) => r,
        Err(why) => {
            tracing::info!(blob.hash = %hash, blob.why = %why, "a blob upload stopped before its end");
            return StatusCode::BAD_REQUEST;
        }
    };
    match put {
        Ok(()) => StatusCode::CREATED,
        Err(drive_files::blob::Error::Corrupt(_)) | Err(drive_files::blob::Error::BadHash(_)) => {
            tracing::warn!(blob.hash = %hash, "a blob upload did not match its hash");
            StatusCode::BAD_REQUEST
        }
        Err(e) => {
            tracing::warn!(blob.hash = %hash, error = %e, "a blob could not be stored");
            StatusCode::INSUFFICIENT_STORAGE
        }
    }
}

/// A body into the store as blob `hash`, a piece at a time. `Err`: the
/// body stopped coming (nothing kept); `Ok(store's answer)` otherwise.
async fn put_streamed(
    blobs: &BlobStore,
    hash: &str,
    body: axum::body::Body,
) -> Result<Result<(), drive_files::blob::Error>, String> {
    use axum::body::HttpBody;
    use futures::StreamExt;
    let kept = match blobs.size(hash).await {
        Ok(len) => len,
        Err(e) => return Ok(Err(e)),
    };
    // Already kept, as long as what comes (a blob of another length was cut
    // short here, and is written again): the bytes are not needed, but they
    // are read to the end and thrown away. A body left unread makes the
    // server close the connection after answering, and a proxy in front
    // (Tailscale serve, Caddy) that reuses it for the next request answers
    // that one 502: a third of a busy uploader's PUTs failed so.
    if kept.is_some() && kept == body.size_hint().exact() {
        let mut s = body.into_data_stream();
        while let Some(piece) = s.next().await {
            piece.map_err(|e| e.to_string())?;
        }
        return Ok(Ok(()));
    }
    let mut w = match blobs.writer(hash).await {
        Ok(w) => w,
        // No room for it a second time, and its length was not said: it is
        // kept if what comes is as long.
        Err(full) if kept.is_some() && body.size_hint().exact().is_none() => {
            let mut s = body.into_data_stream();
            let mut len = 0;
            while let Some(piece) = s.next().await {
                len += piece.map_err(|e| e.to_string())?.len() as u64;
            }
            return Ok(if kept == Some(len) { Ok(()) } else { Err(full) });
        }
        Err(e) => return Ok(Err(e)),
    };
    let mut s = body.into_data_stream();
    while let Some(piece) = s.next().await {
        let piece = match piece {
            Ok(p) => p,
            Err(e) => {
                w.abandon().await;
                return Err(e.to_string());
            }
        };
        if let Err(e) = w.write(piece).await {
            w.abandon().await;
            return Ok(Err(e));
        }
    }
    Ok(w.finish().await)
}

#[cfg(test)]
mod range_tests {
    use super::byte_range;

    #[test]
    fn byte_ranges() {
        assert_eq!(byte_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(byte_range("bytes=900-", 1000), Some((900, 999)));
        assert_eq!(byte_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(byte_range("bytes=0-5000", 1000), Some((0, 999)));
        assert_eq!(byte_range("bytes=0-1,5-9", 1000), Some((0, 1)));
        assert_eq!(byte_range("bytes=1000-", 1000), None);
        assert_eq!(byte_range("bytes=5-1", 1000), None);
        assert_eq!(byte_range("items=0-1", 1000), None);
        assert_eq!(byte_range("bytes=0-0", 0), None);
    }
}

#[cfg(test)]
mod mount_tests {
    use super::*;
    use tower::ServiceExt;

    async fn get_body(app: &Router, url: &str) -> (u16, String) {
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::get(url)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = r.status().as_u16();
        let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        (status, String::from_utf8_lossy(&b).into_owned())
    }

    #[tokio::test]
    async fn a_mounted_app_reaches_the_node_under_its_mount() {
        let (root, studio) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::write(root.path().join("index.html"), "root app").unwrap();
        std::fs::write(studio.path().join("index.html"), "studio app").unwrap();
        let api = Router::new().route("/health", get(|| async { "ok" }));
        let app = mount(
            api,
            vec![
                ("/".into(), root.path().into()),
                ("/studio".into(), studio.path().into()),
            ],
            // Already under the app's prefix: not nested twice.
            &["/studio/api".into()],
        );
        assert_eq!(get_body(&app, "/health").await, (200, "ok".into()));
        assert_eq!(
            get_body(&app, "/studio/api/health").await,
            (200, "ok".into())
        );
        assert_eq!(get_body(&app, "/studio/set/x").await.1, "studio app");
        assert_eq!(
            get_body(&app, "/studio/auth/callback").await.1,
            "studio app"
        );
        assert_eq!(get_body(&app, "/elsewhere").await.1, "root app");
    }

    #[tokio::test]
    async fn a_long_list_is_packed_only_for_who_can_unpack_it() {
        let list = r#"{"path":"Samples/Kick.wav"},"#.repeat(1000);
        let sent = list.clone();
        let app = Router::new().route("/list", get(|| async move { sent }).layer(packed()));
        assert_eq!(get_body(&app, "/list").await, (200, list.clone()));
        let asked = axum::http::Request::get("/list")
            .header("accept-encoding", "gzip")
            .body(axum::body::Body::empty())
            .unwrap();
        let r = app.oneshot(asked).await.unwrap();
        assert_eq!(r.headers()["content-encoding"], "gzip");
        let b = axum::body::to_bytes(r.into_body(), 1 << 20).await.unwrap();
        assert!(b.len() < list.len() / 10, "{} of {}", b.len(), list.len());
    }
}

#[cfg(test)]
mod inline_tests {
    use super::*;
    use tower::ServiceExt;

    fn headers(name: &str, inline: bool) -> axum::http::HeaderMap {
        let mut h = axum::http::HeaderMap::new();
        file_headers(&mut h, name, inline);
        h
    }

    fn hv<'a>(h: &'a axum::http::HeaderMap, k: &str) -> &'a str {
        h.get(k).map_or("", |v| v.to_str().unwrap_or(""))
    }

    #[test]
    fn safe_types_show_in_place_when_asked_and_the_rest_download() {
        let pdf = headers("Chart.pdf", true);
        assert_eq!(hv(&pdf, "content-type"), "application/pdf");
        assert!(hv(&pdf, "content-disposition").starts_with("inline;"));
        // The browser's PDF viewer refuses a sandboxed document.
        assert_eq!(hv(&pdf, "content-security-policy"), "");
        for (name, ty) in [
            ("cover.jpg", "image/jpeg"),
            ("mix.wav", "audio/wav"),
            ("take.mp4", "video/mp4"),
            ("lyrics.txt", "text/plain; charset=utf-8"),
        ] {
            let h = headers(name, true);
            assert_eq!(hv(&h, "content-type"), ty, "{name}");
            assert!(
                hv(&h, "content-disposition").starts_with("inline;"),
                "{name}"
            );
            assert_eq!(hv(&h, "content-security-policy"), "sandbox", "{name}");
            assert_eq!(hv(&h, "x-content-type-options"), "nosniff");
        }
        // Anything that could run is a sandboxed download, asked or not.
        for name in ["page.html", "logo.svg", "app.js", "thing.bin"] {
            let h = headers(name, true);
            assert!(
                hv(&h, "content-disposition").starts_with("attachment;"),
                "{name}"
            );
            assert_eq!(hv(&h, "content-security-policy"), "sandbox", "{name}");
        }
        // Not asked: a download, even a PDF.
        let h = headers("Chart.pdf", false);
        assert!(hv(&h, "content-disposition").starts_with("attachment;"));
        assert_eq!(hv(&h, "content-security-policy"), "sandbox");
        // A name beyond ASCII keeps its name.
        let h = headers("Ave María.pdf", false);
        assert_eq!(
            hv(&h, "content-disposition"),
            "attachment; filename=\"Ave Mar_a.pdf\"; filename*=UTF-8''Ave%20Mar%C3%ADa.pdf"
        );
    }

    #[tokio::test]
    async fn a_blob_shown_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = StorageConfig::Fs {
            root: dir.path().to_string_lossy().into_owned(),
        }
        .blobs()
        .unwrap();
        let hash = blobs.put(b"%PDF-1.7 not really".to_vec()).await.unwrap();
        let app = Router::new()
            .route("/blobs/{hash}", get(get_blob_ranged))
            .with_state(blobs);
        let ask = |url: String, range: bool| {
            let mut r = axum::http::Request::get(url);
            if range {
                r = r.header("range", "bytes=0-3");
            }
            app.clone()
                .oneshot(r.body(axum::body::Body::empty()).unwrap())
        };
        for range in [false, true] {
            let r = ask(format!("/blobs/{hash}?name=Chart.pdf&inline=1"), range)
                .await
                .unwrap();
            let h = r.headers();
            assert_eq!(h["content-type"], "application/pdf");
            assert!(
                h["content-disposition"]
                    .to_str()
                    .unwrap()
                    .starts_with("inline;")
            );
            let r = ask(format!("/blobs/{hash}?name=page.html&inline=1"), range)
                .await
                .unwrap();
            let h = r.headers();
            assert!(
                h["content-disposition"]
                    .to_str()
                    .unwrap()
                    .starts_with("attachment;")
            );
            assert_eq!(h["content-security-policy"], "sandbox");
        }
    }

    /// A whole blob (no `Range`) is sent as it is read, a piece at a time,
    /// and arrives intact; one whose bytes no longer match its hash breaks
    /// off before its end (drive#218: it was read whole into memory).
    #[tokio::test]
    async fn a_whole_blob_is_sent_a_piece_at_a_time_and_checked() {
        use futures::StreamExt;
        let dir = tempfile::tempdir().unwrap();
        let blobs = StorageConfig::Fs {
            root: dir.path().to_string_lossy().into_owned(),
        }
        .blobs()
        .unwrap();
        let whole: Vec<u8> = (0..(PIECE as usize * 3 + 12_345))
            .map(|i| (i * 7 % 251) as u8)
            .collect();
        let hash = blobs.put(whole.clone()).await.unwrap();
        let app = Router::new()
            .route("/blobs/{hash}", get(get_blob_ranged))
            .with_state(blobs.clone());
        let get = |url: String| {
            app.clone().oneshot(
                axum::http::Request::get(url)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
        };
        let r = get(format!("/blobs/{hash}")).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers()["content-length"], whole.len().to_string());
        let mut got = Vec::new();
        let mut pieces = 0;
        let mut body = r.into_body().into_data_stream();
        while let Some(p) = body.next().await {
            let p = p.unwrap();
            assert!(p.len() as u64 <= PIECE, "a piece of {} bytes", p.len());
            pieces += 1;
            got.extend_from_slice(&p);
        }
        assert!(pieces >= 4, "sent in pieces, not whole: {pieces}");
        assert_eq!(got, whole);

        // The blob changed under its name: the body never completes.
        let key = dir.path().join(drive_files::blob::key(&hash));
        let mut bad = whole.clone();
        *bad.last_mut().unwrap() ^= 1;
        std::fs::write(&key, &bad).unwrap();
        let r = get(format!("/blobs/{hash}")).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let mut body = r.into_body().into_data_stream();
        let mut sent = 0usize;
        let mut broke = false;
        while let Some(p) = body.next().await {
            match p {
                Ok(p) => sent += p.len(),
                Err(_) => {
                    broke = true;
                    break;
                }
            }
        }
        assert!(broke, "a changed blob's body breaks off");
        assert!(sent < whole.len(), "never all of it: {sent}");
        let r = get(format!("/blobs/{}", "0".repeat(64))).await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    /// A `PUT` arriving in pieces is kept as the blob only when its bytes
    /// are the hash's; a wrong or broken one leaves nothing behind
    /// (drive#218: it was read whole into memory first).
    #[tokio::test]
    async fn a_blob_put_is_written_as_it_arrives_and_checked() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = StorageConfig::Fs {
            root: dir.path().to_string_lossy().into_owned(),
        }
        .blobs()
        .unwrap();
        let app = Router::new()
            .route("/blobs/{hash}", get(get_blob_ranged).put(put_blob))
            .with_state(blobs.clone());
        let pieces: Vec<Vec<u8>> = (0..5u8).map(|i| vec![i; 3 << 20]).collect();
        let whole = pieces.concat();
        let hash = drive_files::hash::of_bytes(&whole);
        let put = |hash: String, pieces: Vec<Result<Vec<u8>, std::io::Error>>| {
            let body = axum::body::Body::from_stream(futures::stream::iter(pieces));
            app.clone().oneshot(
                axum::http::Request::put(format!("/blobs/{hash}"))
                    .body(body)
                    .unwrap(),
            )
        };
        let r = put("0".repeat(64), pieces.iter().cloned().map(Ok).collect())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "not the hash's bytes");
        let mut broken: Vec<_> = pieces.iter().take(2).cloned().map(Ok).collect();
        broken.push(Err(std::io::Error::other("the connection dropped")));
        let r = put(hash.clone(), broken).await.unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "stopped half way");
        assert!(!blobs.has(&hash).await.unwrap());

        let r = put(hash.clone(), pieces.iter().cloned().map(Ok).collect())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        assert_eq!(blobs.get(&hash).await.unwrap(), whole);
        let left: Vec<_> = std::fs::read_dir(dir.path().join("tmp"))
            .map(|d| d.flatten().map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(left.is_empty(), "no half-written upload stays: {left:?}");
    }

    /// A blob cut short by a crash says so in its length, and the whole
    /// one sent again takes its place.
    #[tokio::test]
    async fn a_blob_cut_short_is_taken_again() {
        let dir = tempfile::tempdir().unwrap();
        let blobs = StorageConfig::Fs {
            root: dir.path().to_string_lossy().into_owned(),
        }
        .blobs()
        .unwrap();
        let bytes = b"a long take".to_vec();
        let hash = blobs.put(bytes.clone()).await.unwrap();
        let file = dir.path().join(drive_files::blob::key(&hash));
        std::fs::write(&file, &bytes[..4]).unwrap();
        let app = blob_routes(PDF_EDITS_MAX).with_state(blobs.clone());
        let ask = |method: &str, body: Vec<u8>| {
            app.clone().oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri(format!("/blobs/{hash}"))
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
        };
        let r = ask("HEAD", Vec::new()).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(hv(r.headers(), "content-length"), "4");
        let r = ask("PUT", bytes.clone()).await.unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        assert_eq!(blobs.get(&hash).await.unwrap(), bytes);
        let r = ask("HEAD", Vec::new()).await.unwrap();
        assert_eq!(hv(r.headers(), "content-length"), "11");
        // Nothing of it left: not there.
        std::fs::write(&file, b"").unwrap();
        let r = ask("HEAD", Vec::new()).await.unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    /// A `PUT` of a blob the node already keeps still reads its body, so
    /// the connection stays open for the next request. Left unread, the
    /// server closed it, and a proxy that reused it answered the next
    /// request 502 (a third of starcommand's uploads through
    /// drive.fasttrackstudio.app).
    #[tokio::test]
    async fn a_put_of_a_kept_blob_leaves_the_connection_usable() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let blobs = StorageConfig::Fs {
            root: dir.path().to_string_lossy().into_owned(),
        }
        .blobs()
        .unwrap();
        let bytes = vec![7u8; 256 << 10];
        let hash = drive_files::hash::of_bytes(&bytes);
        assert_eq!(blobs.put(bytes.clone()).await.unwrap(), hash);
        let app = blob_routes(PDF_EDITS_MAX).with_state(blobs);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "PUT /blobs/{hash} HTTP/1.1\r\nhost: node\r\ncontent-length: {}\r\n\r\n",
            bytes.len()
        );
        for n in 1..=2 {
            c.write_all(head.as_bytes()).await.unwrap();
            c.write_all(&bytes).await.unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            while !got.windows(4).any(|w| w == b"\r\n\r\n") {
                let k = tokio::time::timeout(std::time::Duration::from_secs(5), c.read(&mut buf))
                    .await
                    .expect("an answer")
                    .unwrap();
                assert!(k > 0, "request {n}: the node closed the connection");
                got.extend_from_slice(&buf[..k]);
            }
            let text = String::from_utf8_lossy(&got);
            assert!(text.starts_with("HTTP/1.1 201"), "request {n}: {text}");
            assert!(
                !text.to_ascii_lowercase().contains("connection: close"),
                "{text}"
            );
        }
    }

    /// drive#258: `PUT /blobs/{hash}` is not capped by a body limit, even
    /// one on the whole router, while the PDF edit list (read whole) is.
    /// The limit here is 1 KiB and the upload 32 MiB (past axum's own 2 MiB
    /// default as well), streamed from one reused 1 MiB piece, so the test
    /// shows what a 2 GiB limit would do to a bigger file without sending one.
    #[tokio::test]
    async fn a_streamed_blob_put_goes_past_any_body_limit() {
        const LIMIT: usize = 1 << 10;
        const PIECES: usize = 32;
        let dir = tempfile::tempdir().unwrap();
        let blobs = StorageConfig::Fs {
            root: dir.path().to_string_lossy().into_owned(),
        }
        .blobs()
        .unwrap();
        let app = blob_routes(LIMIT)
            .layer(axum::extract::DefaultBodyLimit::max(LIMIT))
            .with_state(blobs.clone());

        let piece = axum::body::Bytes::from(
            (0..1u32 << 20)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<u8>>(),
        );
        let mut hasher = blake3::Hasher::new();
        for _ in 0..PIECES {
            hasher.update(&piece);
        }
        let hash = hasher.finalize().to_hex().to_string();
        let body = axum::body::Body::from_stream(futures::stream::iter(
            std::iter::repeat_n(piece, PIECES).map(Ok::<_, std::io::Error>),
        ));
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::put(format!("/blobs/{hash}"))
                    .body(body)
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED, "a big upload is kept");
        assert!(blobs.has(&hash).await.unwrap());
        assert_eq!(
            blobs.size(&hash).await.unwrap(),
            Some((PIECES as u64) << 20)
        );

        // The edit list is read whole, so the limit holds there.
        let edits = format!(
            r#"[{{"op":"delete","pages":[{}]}}]"#,
            vec!["1"; LIMIT].join(",")
        );
        let r = app
            .oneshot(
                axum::http::Request::post(format!("/pdf/edit/{hash}"))
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(edits))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }
}

#[cfg(test)]
mod query_tests {
    //! Which org a request is about is read once, as the handlers read it.
    use super::org_of_request;
    use axum::http::{StatusCode, Uri};

    fn of(uri: &str) -> Result<Option<String>, StatusCode> {
        org_of_request(&uri.parse::<Uri>().unwrap())
    }

    #[test]
    fn one_space_in_any_encoding_is_read_decoded() {
        assert_eq!(of("/tree?space=a&path=x"), Ok(Some("a".into())));
        assert_eq!(of("/tree?sp%61ce=a"), Ok(Some("a".into())));
        assert_eq!(of("/tree?space=%64emo"), Ok(Some("demo".into())));
        assert_eq!(
            of("/media/sign?sp%61ce=a"),
            Ok(Some("a".into())),
            "a route with no listed key is still read"
        );
        assert_eq!(of("/stats?space=a%20b"), Ok(Some("a b".into())));
        assert_eq!(of("/shared?org=a"), Ok(Some("a".into())));
        for uri in [
            "/fetch/a/loc?path=x",
            "/index/a/loc",
            "/links/a",
            "/links/%61/0123456789abcdef/version",
            "/links/a/0123456789abcdef?forget=1&space=a",
            "/review/a/night-drive",
        ] {
            assert_eq!(of(uri), Ok(Some("a".into())), "{uri}");
        }
        assert_eq!(of("/links/a+b"), Ok(Some("a+b".into())));
        assert_eq!(of("/health"), Ok(None));
    }

    #[test]
    fn an_org_in_the_path_is_the_one_asked_about() {
        assert_eq!(of("/index/a/loc"), Ok(Some("a".into())));
        assert_eq!(of("/fetch/a/loc?path=x&space=a"), Ok(Some("a".into())));
        // Its handler reads a plus as a plus.
        assert_eq!(of("/fetch/a+b/loc"), Ok(Some("a+b".into())));
        assert_eq!(of("/fetch/a%20b/loc"), Ok(Some("a b".into())));
        assert_eq!(of("/fetch/%6bit%2/loc"), Ok(Some("kit%2".into())));
        assert_eq!(of("/browse/a/pc/list?root=/"), Ok(Some("a".into())));
        for uri in [
            "/fetch/a/loc?path=x&space=b",
            "/fetch/a/loc?path=x&org=b",
            "/index/a/loc?space=b",
            "/browse/a/pc/list?space=b",
            "/fetch/a/loc?path=x&space",
            "/fetch/a/loc?space=",
            "/fetch/%ff/loc",
        ] {
            assert_eq!(of(uri), Err(StatusCode::BAD_REQUEST), "{uri}");
        }
    }

    #[test]
    fn a_second_or_disguised_key_is_refused_in_any_spelling() {
        for uri in [
            "/tree?space=a&space=b",
            "/tree?space=a&sp%61ce=b",
            "/tree?sp%61ce=b&space=a",
            "/tree?space=a&SPACE=b",
            "/tree?space=a&Space=b",
            "/tree?space=a&org=b",
            "/tree?space=a&%6frg=b",
            "/tree?Space=a",
            "/media/sign?space=a&sp%61ce=b",
            "/shared?org=a&org=b",
            "/shared?org=a&space=b",
            "/search?org=a",
            "/tree",
            "/tree?space=",
            "/links/a?space=b",
            "/review/a/night-drive?org=b",
            "/fetch/a/loc?path=x&space=b",
        ] {
            assert_eq!(of(uri), Err(StatusCode::BAD_REQUEST), "{uri}");
        }
    }
}
