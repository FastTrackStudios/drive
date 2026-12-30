//! Review grants select individual immutable renders. The document contains
//! metadata and the conversation. Only Home ever opens the original file.
mod assets;
use super::{gate, stream};
use crate::{catalog::Catalog, transfer};
pub(crate) use assets::Store;
use axum::Extension;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, OriginalUri, Path, Query, State},
    http::{HeaderMap, StatusCode as Code, header},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use drive_files::{
    links::{Link, links_doc},
    now_ms,
};
use loro::{LoroDoc, LoroValue, ValueOrContainer};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    collections::{HashMap, HashSet},
    time::Duration,
};

/// Keep extractor and membership errors in the same format as handler errors.
/// A malformed request must not return any of the submitted words.
pub(crate) async fn answer(r: Response) -> Response {
    match r.status() {
        Code::UNPROCESSABLE_ENTITY
        | Code::BAD_REQUEST
        | Code::UNSUPPORTED_MEDIA_TYPE
        | Code::PAYLOAD_TOO_LARGE => BAD.into_response(),
        Code::UNAUTHORIZED if !r.headers().contains_key(header::CACHE_CONTROL) => {
            AUTH.into_response()
        }
        Code::FORBIDDEN => DENIED.into_response(),
        _ => gate::quiet(r),
    }
}

pub(crate) fn members() -> Router<Catalog> {
    Router::new()
        .route("/reviews/{space}", get(list).post(create))
        .route("/reviews/{space}/{id}", get(member).put(update).delete(end))
        .route("/reviews/{space}/{id}/notes", post(member_note))
        .route("/reviews/{space}/{id}/notes/{note}", put(resolve))
        .layer(DefaultBodyLimit::max(8 << 20))
}
pub(crate) fn guests() -> Router<Catalog> {
    Router::new()
        .route("/reviews/{space}/{id}/guest/session", post(session))
        .route(
            "/reviews/{space}/{id}/guest",
            get(manifest).layer(crate::packed()),
        )
        .route(
            "/reviews/{space}/{id}/guest/audio/{song}/{version}",
            get(audio),
        )
        .route("/reviews/{space}/{id}/guest/notes", post(guest_note))
        .layer(DefaultBodyLimit::max(16 << 10))
}
#[derive(Clone, Serialize, Deserialize, PartialEq)]
struct Source {
    location: String,
    path: String,
    hash: String,
    size: u64,
    mime: String,
}
#[derive(Serialize, Deserialize)]
struct Section {
    name: String,
    at: u64,
    rgb: Option<[u8; 3]>,
}
#[derive(Serialize, Deserialize)]
struct Bar {
    number: i32,
    at: u64,
    /// Meter numerator. Older renders leave the four-beat default to the player.
    #[serde(skip_serializing_if = "Option::is_none")]
    beats: Option<std::num::NonZeroU32>,
}
#[derive(Serialize, Deserialize)]
struct Version {
    id: String,
    label: String,
    rate: u32,
    length: u64,
    start: i64,
    #[serde(default)]
    sections: Vec<Section>,
    #[serde(default)]
    waveform: Vec<f32>,
    #[serde(default)]
    bars: Vec<Bar>,
    published: Option<i64>,
    #[serde(default)]
    note: String,
    lufs: Option<f64>,
    source: Source,
    lossless: Option<Source>,
}
#[derive(Serialize, Deserialize)]
struct Song {
    id: String,
    title: String,
    versions: Vec<Version>,
}
#[derive(Serialize, Deserialize)]
struct Album {
    album: String,
    title: String,
    artist: Option<String>,
    artwork: Option<String>,
    songs: Vec<Song>,
    comments: bool,
    expires: Option<i64>,
    #[serde(skip_serializing)]
    password: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Grant {
    #[serde(default)]
    display: Option<String>,
    selection: Album,
    // A withdrawn render may still have a conversation. Its id must
    // continue to identify the same audio and timeline if published again.
    #[serde(default)]
    renders: HashMap<String, String>,
    verifier: String,
    pass: String,
    ended: bool,
}
#[derive(Debug, Clone, Copy)]
struct Error(Code, &'static str);
impl IntoResponse for Error {
    fn into_response(self) -> Response {
        gate::quiet((self.0, Json(json!({"error":self.1}))).into_response())
    }
}
type Result<T> = std::result::Result<T, Error>;
const BAD: Error = Error(Code::BAD_REQUEST, "invalid");
const MISSING: Error = Error(Code::NOT_FOUND, "missing");
const AUTH: Error = Error(Code::UNAUTHORIZED, "session");
const OFF: Error = Error(Code::SERVICE_UNAVAILABLE, "offline");
const SLOW: Error = Error(Code::TOO_MANY_REQUESTS, "slow");
const SAVE: Error = Error(Code::INTERNAL_SERVER_ERROR, "save");
const DENIED: Error = Error(Code::FORBIDDEN, "forbidden");
fn response(code: Code, v: Value) -> Response {
    gate::quiet((code, Json(v)).into_response())
}
fn empty() -> Response {
    gate::quiet(Code::NO_CONTENT.into_response())
}
fn id_ok(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
fn fresh() -> String {
    gate::hex(&gate::random::<16>())
}
impl Source {
    fn valid(&self) -> bool {
        id_ok(&self.location)
            && self.location != "drive"
            && !self.path.contains(['\\', '\0'])
            && self.path.split('/').all(|x| !matches!(x, "" | "." | ".."))
            && self.size > 0
            && self.hash.len() == 64
            && self.hash.bytes().all(|b| b.is_ascii_hexdigit())
            && matches!(
                self.mime.as_str(),
                "audio/mp4"
                    | "audio/aac"
                    | "audio/mpeg"
                    | "audio/wav"
                    | "audio/flac"
                    | "audio/ogg"
                    | "audio/webm"
            )
    }
}
impl Album {
    async fn validate(&self, c: &Catalog, space: &str) -> Result<()> {
        if !id_ok(&self.album)
            || self.songs.is_empty()
            || self.songs.len() > 256
            || self
                .password
                .as_ref()
                .is_some_and(|p| p.len() > 512 || (!p.is_empty() && p.chars().count() < 8))
            || self.expires.is_some_and(|n| n <= now_ms())
            || self.artwork.as_ref().is_some_and(|a| {
                a.len() > 262144
                    || !(a.starts_with("data:image/png;base64,")
                        || a.starts_with("data:image/jpeg;base64,"))
            })
        {
            return Err(BAD);
        }
        // Registration is persistent, so replacing the selection works while Home sleeps.
        let locations: HashSet<_> = c
            .rooms
            .read(&drive_files::space_doc(space), |d| {
                drive_files::space::locations(d)
                    .into_iter()
                    .filter(|l| l.storage.is_empty())
                    .map(|l| l.id)
                    .collect()
            })
            .await;
        let mut songs = HashSet::new();
        for s in &self.songs {
            if !id_ok(&s.id) || !songs.insert(&s.id) || !(1..=2).contains(&s.versions.len()) {
                return Err(BAD);
            }
            let mut ids = HashSet::new();
            for v in &s.versions {
                if !id_ok(&v.id)
                    || !ids.insert(&v.id)
                    || std::iter::once(&v.source)
                        .chain(&v.lossless)
                        .any(|x| !x.valid() || !locations.contains(&x.location))
                    || v.published.is_some_and(|ms| ms < 0)
                    || v.length == 0
                    || v.rate == 0
                    || v.waveform.len() > 16384
                    || !v.waveform.len().is_multiple_of(2)
                    || v.waveform.iter().any(|x| !(-1.0..=1.0).contains(x))
                    || v.waveform.chunks_exact(2).any(|pair| pair[0] > pair[1])
                    || !v.sections.is_sorted_by_key(|x| x.at)
                    || !v.bars.is_sorted_by_key(|x| x.at)
                    || v.sections.iter().any(|x| x.at > v.length)
                    || v.bars.iter().any(|x| x.at > v.length)
                {
                    return Err(BAD);
                }
            }
        }
        Ok(())
    }
    fn version(&self, song: &str, version: &str) -> Option<&Version> {
        self.songs
            .iter()
            .find(|s| s.id == song)?
            .versions
            .iter()
            .find(|v| v.id == version)
    }
}
impl Grant {
    fn remember(renders: &mut HashMap<String, String>, album: &Album) -> Result<()> {
        for song in &album.songs {
            for v in &song.versions {
                let key = format!("{}/{}", song.id, v.id);
                let identity =
                    serde_json::to_vec(&(&v.source, &v.lossless, v.rate, v.length, v.start))
                        .map_err(|_| SAVE)?;
                let fingerprint = blake3::hash(&identity).to_hex().to_string();
                if let Some(previous) = renders.insert(key, fingerprint.clone())
                    && previous != fingerprint
                {
                    return Err(BAD);
                }
            }
        }
        Ok(())
    }

    fn active(&self) -> Result<()> {
        if self.ended {
            return Err(Error(Code::GONE, "ended"));
        }
        if self
            .selection
            .expires
            .is_some_and(|n| n > 0 && n <= now_ms())
        {
            return Err(Error(Code::GONE, "expired"));
        }
        Ok(())
    }
}
fn read<T: serde::de::DeserializeOwned>(d: &LoroDoc, map: &str, id: &str) -> Option<T> {
    let ValueOrContainer::Value(LoroValue::String(v)) = d.get_map(map).get(id)? else {
        return None;
    };
    serde_json::from_str(&v).ok()
}
fn write<T: Serialize>(d: &LoroDoc, map: &str, id: &str, x: &T) -> Result<()> {
    let v = serde_json::to_string(x).map_err(|_| SAVE)?;
    d.get_map(map).insert(id, v.as_str()).map_err(|_| SAVE)
}
const GRANTS: &str = "reviews";
fn grant(d: &LoroDoc, id: &str) -> Result<Grant> {
    read(d, GRANTS, id).ok_or(MISSING)
}
async fn load(c: &Catalog, space: &str, id: &str) -> Result<Grant> {
    if c.rooms.endings.blocked(stream::Kind::Review, space, id) {
        return Err(Error(Code::GONE, "ended"));
    }
    c.rooms.peek(&links_doc(space), |d| grant(d, id)).await
}
type Pair = Path<(String, String)>;
async fn list(
    State(c): State<Catalog>,
    Path(space): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let reviews = c
        .rooms
        .peek(&links_doc(&space), |d| {
            d.get_map(GRANTS)
                .keys()
                .filter_map(|id| {
                    let g = grant(d, &id).ok()?;
                    let a = g.selection;
                    if q.get("album").is_some_and(|x| *x != a.album) {
                        return None;
                    }
                    Some(json!({
                        "id": id.to_string(), "album": a.album, "title": a.title,
                        "comments": a.comments, "expires": a.expires,
                        "locked": !g.pass.is_empty(), "ended": g.ended
                    }))
                })
                .collect::<Vec<_>>()
        })
        .await;
    response(Code::OK, json!({"reviews":reviews}))
}
async fn password(p: String) -> Result<String> {
    if p.is_empty() {
        Ok(p)
    } else {
        gate::hash(p).await.ok_or(SAVE)
    }
}
async fn create(
    Extension(store): Extension<Store>,
    State(c): State<Catalog>,
    Path(space): Path<String>,
    Json(mut a): Json<Album>,
) -> Result<Response> {
    a.validate(&c, &space).await?;
    let id = fresh();
    let secret = gate::hex(&gate::random::<32>());
    a.expires.get_or_insert(now_ms() + 30 * 86400000);
    let pass = password(a.password.take().unwrap_or_default()).await?;
    let mut renders = HashMap::new();
    Grant::remember(&mut renders, &a)?;
    let g = Grant {
        display: store.save(&mut a).await?,
        selection: a,
        renders,
        pass,
        ended: false,
        verifier: blake3::hash(secret.as_bytes()).to_hex().to_string(),
    };
    c.rooms
        .edit(&links_doc(&space), "review", |d| write(d, GRANTS, &id, &g))
        .await
        .map_err(|_| SAVE)??;
    Ok(response(Code::CREATED, json!({"id":id,"secret":secret})))
}
async fn update(
    Extension(store): Extension<Store>,
    State(c): State<Catalog>,
    Path((space, id)): Pair,
    Json(mut a): Json<Album>,
) -> Result<Response> {
    a.validate(&c, &space).await?;
    let current = load(&c, &space, &id).await?;
    if current.ended || current.selection.album != a.album {
        return Err(BAD);
    }
    let mut prior = current.renders;
    Grant::remember(&mut prior, &current.selection)?;
    Grant::remember(&mut prior, &a)?;
    let display = store.save(&mut a).await?;
    let pass = match a.password.take() {
        Some(p) => Some(password(p).await?),
        None => None,
    };
    c.rooms
        .edit(&links_doc(&space), "review", |d| {
            let mut g = grant(d, &id)?;
            if g.ended || g.selection.album != a.album {
                return Err(BAD);
            }
            Grant::remember(&mut g.renders, &g.selection)?;
            Grant::remember(&mut g.renders, &a)?;
            a.expires = a.expires.or(g.selection.expires);
            if let Some(p) = pass {
                g.pass = p
            }
            g.selection = a;
            g.display = display;
            write(d, GRANTS, &id, &g)
        })
        .await
        .map_err(|_| SAVE)??;
    stream::changed();
    Ok(empty())
}
async fn end(State(c): State<Catalog>, Path((space, id)): Pair) -> Result<Response> {
    c.rooms.endings.begin(stream::Kind::Review, &space, &id);
    // Once requested, finish saving even if the phone disconnects.
    tokio::spawn(save_end(c, space, id))
        .await
        .map_err(|_| SAVE)?
}

async fn save_end(c: Catalog, space: String, id: String) -> Result<Response> {
    let doc = links_doc(&space);
    let ends = &c.rooms.endings;
    let result = c
        .rooms
        .edit(&doc, "review", |d| {
            let mut g = grant(d, &id)?;
            g.ended = true;
            write(d, GRANTS, &id, &g)
        })
        .await
        .map_err(|_| SAVE)?;
    if matches!(result, Err(Error(Code::NOT_FOUND, _))) {
        ends.finish(stream::Kind::Review, &space, &id);
    }
    result?;
    if !c.rooms.sync.flush_document(&doc).await {
        return Err(SAVE);
    }
    ends.finish(stream::Kind::Review, &space, &id);
    Ok(empty())
}

// A session is scoped to one grant, its password generation and this node.
const COOKIE: &str = "drive_review";
fn claim(space: &str, id: &str, g: &Grant, stamp: &str) -> Vec<u8> {
    serde_json::to_vec(&(space, id, &g.verifier, &g.pass, stamp)).unwrap()
}
fn authorized(store: &Store, space: &str, id: &str, g: &Grant, h: &HeaderMap) -> Result<String> {
    g.active()?;
    for value in gate::cookies(h, COOKIE) {
        let Some((stamp, mac)) = value.rsplit_once('.') else {
            continue;
        };
        let Some((deadline, nonce)) = stamp.split_once('.') else {
            continue;
        };
        if deadline.parse::<i64>().unwrap_or(0) <= now_ms() {
            continue;
        }
        let Some(bytes) = gate::unhex(mac) else {
            continue;
        };
        if ring::hmac::verify(&store.key, &claim(space, id, g, stamp), &bytes).is_ok() {
            return Ok(nonce.to_string());
        }
    }
    Err(AUTH)
}
#[derive(Deserialize)]
struct Login {
    secret: String,
    password: Option<String>,
}
fn renew(
    store: &Store,
    space: &str,
    id: &str,
    g: &Grant,
    nonce: &str,
    path: &str,
    h: &HeaderMap,
    r: &mut Response,
) {
    let stamp = format!("{}.{}", now_ms() + 1800000, nonce);
    let mac = ring::hmac::sign(&store.key, &claim(space, id, g, &stamp));
    gate::set_cookie(
        &format!(
            "{COOKIE}={stamp}.{}; Path={path}; Max-Age=1800",
            gate::hex(mac.as_ref())
        ),
        h,
        r,
    );
}
async fn session(
    Extension(store): Extension<Store>,
    State(c): State<Catalog>,
    Path((space, id)): Pair,
    OriginalUri(uri): OriginalUri,
    h: HeaderMap,
    Json(login): Json<Login>,
) -> Result<Response> {
    let g = load(&c, &space, &id).await?;
    if blake3::hash(login.secret.as_bytes()).to_hex().as_str() != g.verifier {
        return Err(MISSING);
    }
    g.active()?;
    if !g.pass.is_empty() {
        let wrong = Error(Code::UNAUTHORIZED, "password");
        let l = Link {
            token: id.clone(),
            pass: g.pass.clone(),
            ..Link::default()
        };
        gate::unlock(&space, &l, login.password.ok_or(wrong)?)
            .await
            .map_err(|s| {
                if matches!(s, gate::Shut::Slow) {
                    SLOW
                } else {
                    wrong
                }
            })?;
    }
    let mut r = empty();
    renew(
        &store,
        &space,
        &id,
        &g,
        &fresh(),
        &gate::base(&uri, "/session"),
        &h,
        &mut r,
    );
    Ok(r)
}
fn note_map(id: &str) -> String {
    format!("review-notes-{id}")
}
fn threads(d: &LoroDoc, id: &str, visible: Option<&Album>) -> Vec<Note> {
    let map = note_map(id);
    let mut all: Vec<Note> = d
        .get_map(map.as_str())
        .keys()
        .filter_map(|k| read::<Note>(d, &map, &k))
        .filter(|n| {
            visible
                .is_none_or(|a| a.comments && a.version(&n.words.song, &n.words.version).is_some())
        })
        .collect();
    all.sort_by_key(|n| n.written);
    all
}
const CHANGED: &str = "review-changed";
const REVISIONS: &str = "review-conversations";
fn media_key(s: &str, v: &str, lossless: bool) -> String {
    format!("{s}/{v}/{lossless}")
}
fn changed(d: &LoroDoc, id: &str) -> BTreeSet<String> {
    read(d, CHANGED, id).unwrap_or_default()
}

// Compute the validator before loading display data or assembling notes.
// Only the selected locations contribute to a guest's online state.
fn snapshot(
    d: &LoroDoc,
    id: &str,
    g: &Grant,
    h: &HeaderMap,
    online: Option<&HashSet<String>>,
) -> Result<(axum::http::HeaderValue, BTreeSet<String>, Option<Vec<Note>>)> {
    let files = changed(d, id);
    let mut hash = blake3::Hasher::new_derive_key("drive review view v1");
    hash.update(id.as_bytes());
    for map in [GRANTS, CHANGED, REVISIONS] {
        if let Some(ValueOrContainer::Value(LoroValue::String(value))) = d.get_map(map).get(id) {
            hash.update(value.as_bytes());
        }
        hash.update(&[0]);
    }
    if let Some(locations) = online {
        hash.update(b"guest");
        for v in g.selection.songs.iter().flat_map(|s| &s.versions) {
            for src in std::iter::once(&v.source).chain(&v.lossless) {
                hash.update(&[locations.contains(&src.location) as u8]);
            }
        }
    }
    let tag = format!("\"{}\"", hash.finalize().to_hex());
    let same = h
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|x| x.to_str().ok())
        .flat_map(|x| x.split(','))
        .any(|x| x.trim().trim_start_matches("W/") == tag || x.trim() == "*");
    Ok((
        tag.parse().map_err(|_| SAVE)?,
        files,
        (!same).then(|| threads(d, id, online.map(|_| &g.selection))),
    ))
}
fn tagged(tag: axum::http::HeaderValue, body: Option<Value>) -> Response {
    let mut r = match body {
        Some(v) => response(Code::OK, v),
        None => gate::quiet(Code::NOT_MODIFIED.into_response()),
    };
    r.headers_mut().insert(header::ETAG, tag);
    r
}
async fn member(
    Extension(store): Extension<Store>,
    State(c): State<Catalog>,
    Path((space, id)): Pair,
    h: HeaderMap,
) -> Result<Response> {
    let (mut g, (tag, files, notes)) = c
        .rooms
        .peek(&links_doc(&space), |d| {
            let g = grant(d, &id)?;
            let data = snapshot(d, &id, &g, &h, None)?;
            Ok::<_, Error>((g, data))
        })
        .await?;
    let Some(notes) = notes else {
        return Ok(tagged(tag, None));
    };
    store.fill(&mut g).await;
    let mut v = json!(g.selection);
    for (i, s) in g.selection.songs.iter().enumerate() {
        for (j, x) in s.versions.iter().enumerate() {
            for (lossless, key) in [(false, "source"), (true, "lossless")] {
                if files.contains(&media_key(&s.id, &x.id, lossless)) {
                    v["songs"][i]["versions"][j][key]["changed"] = json!(true);
                }
            }
        }
    }
    v["threads"] = json!(notes);
    v["ended"] = json!(g.ended);
    v["locked"] = json!(!g.pass.is_empty());
    Ok(tagged(tag, Some(v)))
}
async fn manifest(
    Extension(store): Extension<Store>,
    State(c): State<Catalog>,
    Path((space, id)): Pair,
    OriginalUri(uri): OriginalUri,
    h: HeaderMap,
) -> Result<Response> {
    let initial = load(&c, &space, &id).await?;
    authorized(&store, &space, &id, &initial, &h)?;
    // The sync connection can precede the media endpoint by several seconds.
    let online: HashSet<_> = c
        .rooms
        .agents_speaking(&space)
        .await
        .into_iter()
        .filter(|(_, caps)| caps.can(drive_proto::cap::PROVIDE))
        .map(|(device, _)| device)
        .collect();
    let streaming = c.rooms.transfer.get().is_some();
    let locations: HashSet<String> = c
        .rooms
        .read(&drive_files::space_doc(&space), |d| {
            let endpoints = drive_files::space::endpoints(d);
            drive_files::space::locations(d)
                .into_iter()
                .filter(|l| {
                    streaming
                        && l.storage.is_empty()
                        && online.contains(&l.device)
                        && endpoints.contains_key(&l.device)
                })
                .map(|l| l.id)
                .collect()
        })
        .await;
    let (mut g, nonce, (tag, files, notes)) = c
        .rooms
        .peek(&links_doc(&space), |d| {
            let g = grant(d, &id)?;
            if c.rooms.endings.blocked(stream::Kind::Review, &space, &id) {
                return Err(Error(Code::GONE, "ended"));
            }
            let nonce = authorized(&store, &space, &id, &g, &h)?;
            let data = snapshot(d, &id, &g, &h, Some(&locations))?;
            Ok::<_, Error>((g, nonce, data))
        })
        .await?;
    let body = if let Some(t) = notes {
        store.fill(&mut g).await;
        let a = &g.selection;
        let mut v = json!({"title":a.title, "artist":a.artist, "artwork":a.artwork, "comments":a.comments, "expires":a.expires, "songs":[]});
        let mut songs = Vec::new();
        for s in &a.songs {
            let mut versions = Vec::new();
            for x in &s.versions {
                let media = |src: &Source| json!({"online":locations.contains(&src.location),"size":src.size,"mime":src.mime});
                let mut view = json!({"id":x.id,"label":x.label,"rate":x.rate,"length":x.length,"start":x.start,
                "sections":x.sections,"waveform":x.waveform,"bars":x.bars,"published":x.published,"note":x.note,"lufs":x.lufs,
                "online":locations.contains(&x.source.location),"size":x.source.size,"mime":x.source.mime,
                "lossless":x.lossless.as_ref().map(media)});
                if files.contains(&media_key(&s.id, &x.id, false)) {
                    view["changed"] = json!(true);
                }
                if files.contains(&media_key(&s.id, &x.id, true)) {
                    view["lossless"]["changed"] = json!(true);
                }
                versions.push(view);
            }
            songs.push(json!({"id":s.id,"title":s.title,"versions":versions}));
        }
        v["songs"] = Value::Array(songs);
        v["threads"] = json!(t);
        Some(v)
    } else {
        None
    };
    let mut r = tagged(tag, body);
    renew(
        &store,
        &space,
        &id,
        &g,
        &nonce,
        &gate::base(&uri, ""),
        &h,
        &mut r,
    );
    Ok(r)
}
fn selected<'a>(a: &'a Album, s: &str, v: &str, lossless: bool) -> Result<&'a Source> {
    let version = a.version(s, v).ok_or(MISSING)?;
    if lossless {
        version.lossless.as_ref().ok_or(MISSING)
    } else {
        Ok(&version.source)
    }
}
async fn audio(
    Extension(store): Extension<Store>,
    State(c): State<Catalog>,
    Path((space, id, s, v)): Path<(String, String, String, String)>,
    Query(q): Query<HashMap<String, String>>,
    h: HeaderMap,
) -> Result<Response> {
    let g = load(&c, &space, &id).await?;
    authorized(&store, &space, &id, &g, &h)?;
    let lossless = match q.get("quality").map(String::as_str) {
        None => false,
        Some("lossless") => true,
        _ => return Err(BAD),
    };
    let src = selected(&g.selection, &s, &v, lossless)?.clone();
    let ranges = h.get_all(header::RANGE);
    if ranges.iter().count() > 1
        || ranges.iter().any(|r| {
            r.to_str().map_or(true, |s| {
                s.contains(',') || crate::byte_range(s, src.size).is_none()
            })
        })
    {
        let mut r = Error(Code::RANGE_NOT_SATISFIABLE, "range").into_response();
        r.headers_mut().insert(
            header::CONTENT_RANGE,
            format!("bytes */{}", src.size).parse().map_err(|_| BAD)?,
        );
        return Ok(r);
    }
    let device = transfer::location_device(&c.rooms, &space, &src.location)
        .await
        .ok_or(OFF)?;
    if !c
        .rooms
        .agent_speaks(&space, &device)
        .await
        .is_some_and(|caps| caps.can(drive_proto::cap::PROVIDE))
    {
        return Err(OFF);
    }
    let ask = drive_proto::Browse::ProvideLocation {
        location: src.location.clone(),
        path: src.path.clone(),
    };
    let provided =
        match transfer::provide_with_wait(&c.rooms, &space, &device, ask, Duration::from_secs(6))
            .await
        {
            Ok(Some((p, source, _)))
                if p.size == src.size && p.hash.eq_ignore_ascii_case(&src.hash) =>
            {
                Some((p, source))
            }
            Ok(Some(_)) => None,
            // Home resolved the location but could not find the selected file.
            Err(crate::rooms::FetchError::Refused(reason))
                if reason == drive_proto::BROWSE_ENTRY_MISSING =>
            {
                None
            }
            _ => return Err(OFF),
        };
    let mismatch = provided.is_none();
    let key = media_key(&s, &v, lossless);
    let doc = links_doc(&space);
    if c.rooms.peek(&doc, |d| changed(d, &id).contains(&key)).await != mismatch {
        c.rooms
            .edit(&doc, "review", |d| {
                let mut files = changed(d, &id);
                if mismatch {
                    files.insert(key);
                } else {
                    files.remove(&key);
                }
                write(d, CHANGED, &id, &files)
            })
            .await
            .map_err(|_| SAVE)??;
    }
    let (p, source) = provided.ok_or(Error(Code::CONFLICT, "changed"))?;
    let t = c.rooms.transfer.get().ok_or(OFF)?;
    let tag = format!("\"{}\"", super::revision(&id, &src.hash));
    let mut request = h.clone();
    if crate::requested_range(&h, &tag).is_none() {
        request.remove(header::RANGE);
    }
    request.remove(header::IF_RANGE);
    let mut r = transfer::respond(
        t,
        &p,
        source,
        &request,
        transfer::Reply {
            name: "render.wav".into(),
            cache: None,
            inline: true,
        },
    );
    r.headers_mut()
        .insert(header::CONTENT_TYPE, src.mime.parse().map_err(|_| BAD)?);
    r.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        header::HeaderValue::from_static("inline"),
    );
    // The request was authenticated at open. Its original cookie deadline
    // must not interrupt a long stream while heartbeat cookies rotate.
    let state = std::sync::Arc::new((c, space, id, s, v, g.pass, g.verifier, src, device));
    Ok(stream::guarded(
        gate::quiet(crate::with_validator(r, &tag)),
        move || {
            let state = state.clone();
            async move {
                let (c, space, id, s, v, pass, verifier, src, device) = &*state;
                let Ok(g) = load(c, space, id).await else {
                    return false;
                };
                g.active().is_ok()
                    && &g.pass == pass
                    && &g.verifier == verifier
                    && c.rooms.agent_speaks(space, device).await.is_some()
                    && selected(&g.selection, s, v, lossless).ok() == Some(src)
            }
        },
    ))
}

#[derive(Deserialize, Serialize)]
struct Words {
    song: String,
    version: String,
    at: u64,
    until: Option<u64>,
    by: String,
    body: String,
    parent: Option<String>,
}
#[derive(Deserialize, Serialize)]
struct Note {
    id: String,
    #[serde(flatten)]
    words: Words,
    member: bool,
    done: bool,
    written: i64,
}
static PER_SESSION: gate::Tally = gate::Tally::new(10, Duration::from_secs(60));
static PER_LINK: gate::Tally = gate::Tally::new(60, Duration::from_secs(60));
async fn post_note(
    c: &Catalog,
    space: &str,
    id: &str,
    h: Option<(&Store, &HeaderMap)>,
    mut w: Words,
) -> Result<Response> {
    w.by = w.by.trim().into();
    w.body = w.body.trim().into();
    if !(1..=60).contains(&w.by.chars().count())
        || !(1..=2000).contains(&w.body.chars().count())
        || w.by.chars().any(char::is_control)
    {
        return Err(BAD);
    }
    let note = c
        .rooms
        .edit(&links_doc(space), "review", |d| {
            let g = grant(d, id)?;
            if let Some((store, headers)) = h {
                if c.rooms.endings.blocked(stream::Kind::Review, space, id) {
                    return Err(Error(Code::GONE, "ended"));
                }
                let key = authorized(store, space, id, &g, headers)?;
                if !g.selection.comments {
                    return Err(DENIED);
                }
                if !PER_SESSION.take(&key) || !PER_LINK.take(id) {
                    return Err(SLOW);
                }
            }
            let version = g.selection.version(&w.song, &w.version).ok_or(MISSING)?;
            if w.at >= version.length || w.until.is_some_and(|x| x <= w.at || x > version.length) {
                return Err(BAD);
            }
            let map = note_map(id);
            if h.is_some() && d.get_map(map.as_str()).len() >= 2000 {
                return Err(Error(Code::TOO_MANY_REQUESTS, "full"));
            }
            if let Some(parent) = &w.parent {
                let n = read::<Note>(d, &map, parent).ok_or(MISSING)?;
                if n.words.parent.is_some()
                    || n.words.song != w.song
                    || n.words.version != w.version
                {
                    return Err(MISSING);
                }
            }
            let n = Note {
                id: fresh(),
                words: w,
                member: h.is_none(),
                written: now_ms(),
                done: false,
            };
            write(d, &map, &n.id, &n)?;
            write(d, REVISIONS, id, &fresh())?;
            Ok(n)
        })
        .await
        .map_err(|_| SAVE)??;
    Ok(response(Code::CREATED, json!(note)))
}
async fn guest_note(
    Extension(store): Extension<Store>,
    State(c): State<Catalog>,
    Path((space, id)): Pair,
    h: HeaderMap,
    Json(w): Json<Words>,
) -> Result<Response> {
    post_note(&c, &space, &id, Some((&store, &h)), w).await
}
async fn member_note(
    State(c): State<Catalog>,
    Path((space, id)): Pair,
    Json(w): Json<Words>,
) -> Result<Response> {
    post_note(&c, &space, &id, None, w).await
}
#[derive(Deserialize)]
struct Decision {
    done: bool,
}
async fn resolve(
    State(c): State<Catalog>,
    Path((space, id, note)): Path<(String, String, String)>,
    Json(x): Json<Decision>,
) -> Result<Response> {
    c.rooms
        .edit(&links_doc(&space), "review", |d| {
            grant(d, &id)?;
            let map = note_map(&id);
            let mut n = read::<Note>(d, &map, &note).ok_or(MISSING)?;
            if n.words.parent.is_some() {
                return Err(BAD);
            }
            n.done = x.done;
            write(d, &map, &note, &n)?;
            write(d, REVISIONS, &id, &fresh())
        })
        .await
        .map_err(|_| SAVE)??;
    Ok(empty())
}
