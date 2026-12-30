//! What a link's holder sees and hears of a file before downloading it: a
//! sound's waveform and the names of its sections, a thumbnail, a PDF's
//! pages as pictures. All of it is shown whether or not the link lets
//! files be downloaded.
//!
//! Waveforms and thumbnails are the file's sidecars (`crate::sidecars`),
//! made when there are none yet. Pages are drawn on the node, a few at a
//! time, and the last ones drawn are kept in memory.

use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use drive_files::projects::Part;
use drive_sidecars::peaks::Peaks;
use drive_sidecars::{Kind, full_key, sampled_key};
use drive_view::pdf::PdfDoc;
use serde::Serialize;
use serde_json::json;
use tokio::sync::Semaphore;

use super::gate::quiet;
use super::{Resolved, enter, media_of};
use crate::catalog::{Catalog, q};
use crate::sidecars::{self, Of, Row, Sidecars};
use crate::store::Found;

/// How many columns a waveform is drawn with.
const COLUMNS: usize = 1200;
/// The biggest PDF whose pages are drawn.
const PDF_MAX: u64 = 100 << 20;
/// How wide a page is drawn, in pixels.
const NARROWEST: u32 = 200;
const WIDEST: u32 = 2000;
/// The tallest a page is drawn, however long and thin it is.
const TALLEST: f32 = 8000.0;

/// What the preview routes work with.
#[derive(Clone)]
pub(crate) struct Previews {
    pub catalog: Catalog,
    pub sc: Arc<Sidecars>,
}

/// Why there is no preview: the status, and its state in one word.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Without(StatusCode, &'static str);

const NOT_HERE: Without = Without(StatusCode::NOT_FOUND, "missing");
const FAILED: Without = Without(StatusCode::NOT_FOUND, "failed");
const OFFLINE: Without = Without(StatusCode::NOT_FOUND, "offline");
const TOO_BIG: Without = Without(StatusCode::PAYLOAD_TOO_LARGE, "too-big");

impl IntoResponse for Without {
    fn into_response(self) -> Response {
        // The words are the page's: what went wrong in detail (a computer's
        // name, a path on it) is for the traces.
        let why = match self.1 {
            "offline" | "outdated" => "The computer that has this file is off.",
            "no-generator" => "There is no preview of this kind of file.",
            "too-big" => "This PDF is too big to show here.",
            "busy" => "Previews are busy. Try again in a moment.",
            "failed" => "This file could not be shown.",
            _ => "There is no preview of this file.",
        };
        let said = json!({ "state": self.1, "why": why, "error": why });
        quiet((self.0, Json(said)).into_response())
    }
}

/// An answer its own browser may keep a while, and nobody between.
fn private(mut r: Response) -> Response {
    r.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    r
}

/// The last things asked for, up to a total weight.
struct Kept<V> {
    max: usize,
    /// Newest first: key, weight, value.
    held: Mutex<VecDeque<(String, usize, V)>>,
}

impl<V: Clone> Kept<V> {
    const fn new(max: usize) -> Kept<V> {
        Kept {
            max,
            held: Mutex::new(VecDeque::new()),
        }
    }

    fn get(&self, key: &str) -> Option<V> {
        let mut held = self.held.lock().expect("what is kept");
        let at = held.iter().position(|(k, _, _)| k == key)?;
        let one = held.remove(at)?;
        let v = one.2.clone();
        held.push_front(one);
        Some(v)
    }

    fn put(&self, key: String, weight: usize, v: V) {
        let mut held = self.held.lock().expect("what is kept");
        held.retain(|(k, _, _)| *k != key);
        held.push_front((key, weight, v));
        let mut room = self.max;
        held.retain(|(_, weight, _)| match room.checked_sub(*weight) {
            Some(left) => {
                room = left;
                true
            }
            None => false,
        });
    }
}

// ── sidecars ────────────────────────────────────────────────────────────

/// A file's sidecar, made if there is none: from the node's own copy of its
/// bytes, else on the computer that has it.
async fn sidecar(
    p: &Previews,
    r: &Resolved,
    part: &Part,
    f: &Found,
    kind: Kind,
) -> Result<Row, Without> {
    let full = r.tree_hash(part, f).or_else(|| r.kept_hash(part, f));
    let sampled = Some(f.sampled.as_str()).filter(|s| !s.is_empty());
    let keys: Vec<String> = full
        .map(full_key)
        .into_iter()
        .chain(sampled.map(sampled_key))
        .collect();
    for key in &keys {
        if let Some(row) = p.sc.row(key, kind).await
            && row.version >= kind.version()
        {
            return Ok(row);
        }
    }
    // The node's own bytes go by their full hash; a computer keeps what it
    // makes under the sampled one.
    let here = match full {
        Some(h) => p.sc.keeps(h).await,
        None => false,
    };
    let key = if here { keys.first() } else { keys.last() };
    let of = Of {
        key: key.ok_or(NOT_HERE)?,
        name: &f.name,
        hash: full.filter(|_| here),
        at: (!part.in_tree()).then(|| [r.space_of(part), part.location.as_str(), f.path.as_str()]),
    };
    sidecars::have(&p.sc, &p.catalog.rooms, kind, &of)
        .await
        .map_err(|(state, _)| Without(StatusCode::NOT_FOUND, state))
}

/// `GET /s/{space}/{token}/peaks?part=&path=`: a sound's waveform and its
/// named sections.
pub(crate) async fn peaks(
    UrlPath((space, token)): UrlPath<(String, String)>,
    State(p): State<Previews>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let r = match enter(&p.catalog, &space, &token, &headers).await {
        Ok(r) => r,
        Err(shut) => return shut.into_response(),
    };
    let Some((part, f)) = r.find(q(&query, "part"), q(&query, "path")) else {
        return NOT_HERE.into_response();
    };
    match waveform(&p, &r, part, f).await {
        Ok(w) => private(Json(w).into_response()),
        Err(without) => without.into_response(),
    }
}

/// A sound as the page draws it.
#[derive(Debug, PartialEq, Serialize)]
struct Waveform {
    seconds: f64,
    /// Each column's lowest and highest sample, 127 being full scale.
    lo: Vec<i32>,
    hi: Vec<i32>,
    sections: Vec<Section>,
}

impl Waveform {
    fn of(p: &Peaks, sections: Vec<Section>) -> Waveform {
        let step = |v: f32| (v * 127.0).round() as i32;
        let (lo, hi) = p
            .columns(COLUMNS)
            .into_iter()
            .map(|(lo, hi)| (step(lo), step(hi)))
            .unzip();
        Waveform {
            seconds: p.seconds(),
            lo,
            hi,
            sections,
        }
    }
}

async fn waveform(p: &Previews, r: &Resolved, part: &Part, f: &Found) -> Result<Waveform, Without> {
    let row = sidecar(p, r, part, f, Kind::Peaks).await?;
    let bytes = p.sc.blobs.get(&row.blob).await.map_err(|e| {
        tracing::warn!(sidecar.source = %row.source, error = %e, "a waveform's bytes are gone");
        NOT_HERE
    })?;
    let peaks = Peaks::decode(&bytes).map_err(|e| {
        tracing::warn!(sidecar.source = %row.source, error = %e, "a waveform did not read");
        FAILED
    })?;
    p.sc.touch(&row.source, &row.kind);
    let sections = sections(p, r, part, f, &row.source).await;
    Ok(Waveform::of(&peaks, sections))
}

/// `GET /s/{space}/{token}/thumb?part=&path=&w=256|1024`: a file's picture.
pub(crate) async fn thumb(
    UrlPath((space, token)): UrlPath<(String, String)>,
    State(p): State<Previews>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let r = match enter(&p.catalog, &space, &token, &headers).await {
        Ok(r) => r,
        Err(shut) => return shut.into_response(),
    };
    let Some((part, f)) = r.find(q(&query, "part"), q(&query, "path")) else {
        return NOT_HERE.into_response();
    };
    let kind = match q(&query, "w").parse::<u32>() {
        Ok(w) if w > 256 => Kind::Thumb1024,
        _ => Kind::Thumb256,
    };
    match sidecar(&p, &r, part, f, kind).await {
        Ok(row) => {
            let picture = sidecars::serve(&p.sc, &row).await;
            if picture.status().is_success() {
                private(crate::with_validator(picture, &r.validator(&row.blob)))
            } else {
                NOT_HERE.into_response()
            }
        }
        Err(without) => without.into_response(),
    }
}

// ── a sound's sections ──────────────────────────────────────────────────

/// How many sections a sound has at most, and how long a name is.
const SECTIONS: usize = 200;
const NAME: usize = 120;
/// How much of a WAV is looked through for them: its chunks' heads, and of
/// a chunk its first bytes.
const CHUNKS: usize = 64;
const CHUNK: u64 = 64 << 10;
/// The waveform does not wait longer for them.
const PATIENCE: Duration = Duration::from_secs(6);

/// The sections of the last sounds, by content.
static NAMED: Kept<Arc<Vec<Section>>> = Kept::new(200);

/// A named place in a sound ("Chorus"), until the next one.
#[derive(Clone, Debug, PartialEq, Serialize)]
struct Section {
    /// Seconds from its start.
    at: f64,
    name: String,
}

/// A sound's sections: a WAV's own markers; none for other files, and none
/// when they cannot be read now (the waveform is worth showing without).
async fn sections(
    p: &Previews,
    r: &Resolved,
    part: &Part,
    f: &Found,
    source: &str,
) -> Vec<Section> {
    let ext = f.name.rsplit_once('.').map_or("", |(_, e)| e);
    if !["wav", "wave", "bwf"].contains(&ext.to_ascii_lowercase().as_str()) {
        return Vec::new();
    }
    if let Some(known) = NAMED.get(source) {
        return known.to_vec();
    }
    let c = &p.catalog;
    let size = u64::try_from(f.size).unwrap_or(0);
    let read = chunks(size, |from, to| super::read(c, r, part, f, from, to));
    let found = match tokio::time::timeout(PATIENCE, read).await {
        Ok(Ok(chunks)) => cues(&chunks),
        Ok(Err(e)) => {
            tracing::debug!(share.space = %r.space, error = %e, "a sound's markers were not read");
            return Vec::new();
        }
        Err(_) => {
            tracing::debug!(share.space = %r.space, "a sound's markers took too long to read");
            return Vec::new();
        }
    };
    NAMED.put(source.to_string(), 1, Arc::new(found.clone()));
    found
}

/// What of a WAV says where its markers are and what they are called.
#[derive(Debug, Default, PartialEq)]
struct Chunks {
    /// Samples a second, from `fmt `.
    rate: u32,
    cue: Bytes,
    lists: Vec<Bytes>,
}

fn le32(b: &[u8], at: usize) -> Option<u32> {
    let b = b.get(at..at + 4)?;
    Some(u32::from_le_bytes(b.try_into().ok()?))
}

/// A chunk's name and length, from its head.
fn head(b: &[u8]) -> Option<([u8; 4], u64)> {
    let id = b.get(..4)?.try_into().ok()?;
    Some((id, u64::from(le32(b, 4)?)))
}

/// Walk a WAV's chunks (RIFF, or RF64 and BW64 for the ones over 4 GB),
/// reading the few that matter and stepping over the sound itself. `read`
/// gives the file's bytes `from..to`.
async fn chunks<F, R>(size: u64, read: F) -> std::io::Result<Chunks>
where
    F: Fn(u64, u64) -> R,
    R: Future<Output = std::io::Result<Bytes>>,
{
    let mut out = Chunks::default();
    // A stretch of the file already read: heads close together are one read.
    let mut near = read(0, CHUNK).await?;
    let mut near_at = 0u64;
    let riff = matches!(near.get(..4), Some(b"RIFF" | b"RF64" | b"BW64"));
    if !riff || near.get(8..12) != Some(&b"WAVE"[..]) {
        return Ok(out);
    }
    let mut at = 12u64;
    let mut sound = 0u64;
    for _ in 0..CHUNKS {
        if at.saturating_add(8) > size {
            break;
        }
        let seen = within(&near, near_at, at);
        let whole = head(&seen)
            .is_some_and(|(id, len)| !matters(&id) || seen.len() as u64 >= 8 + len.min(CHUNK));
        if !whole {
            near = read(at, at + 8 + CHUNK).await?;
            near_at = at;
        }
        let seen = within(&near, near_at, at);
        let Some((id, len)) = head(&seen) else { break };
        if matters(&id) {
            let end = seen.len().min(8 + len.min(CHUNK) as usize);
            let body = seen.slice(8..end);
            match &id {
                b"ds64" => sound = long_sound(&body),
                b"fmt " => out.rate = le32(&body, 4).unwrap_or(0),
                b"cue " => out.cue = body,
                _ => out.lists.push(body),
            }
        }
        // A sound too long for its chunk's length says it in `ds64`.
        let len = match &id {
            b"data" if len == u64::from(u32::MAX) => sound,
            _ => len,
        };
        at = at.saturating_add(8 + (len & 1)).saturating_add(len);
    }
    Ok(out)
}

fn matters(id: &[u8; 4]) -> bool {
    matches!(id, b"ds64" | b"fmt " | b"cue " | b"LIST")
}

/// What of `near` (the file from `near_at` on) is at `at` and after.
fn within(near: &Bytes, near_at: u64, at: u64) -> Bytes {
    let skip = at
        .checked_sub(near_at)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| *n <= near.len());
    skip.map_or_else(Bytes::new, |n| near.slice(n..))
}

/// The length of the sound, from a `ds64` chunk.
fn long_sound(b: &[u8]) -> u64 {
    b.get(8..16)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u64::from_le_bytes)
}

/// A WAV's markers with their names, in order: its cue points, at their
/// sample over the sample rate, called as its labels say.
fn cues(c: &Chunks) -> Vec<Section> {
    let points = le32(&c.cue, 0).unwrap_or(0) as usize;
    if c.rate == 0 || points == 0 {
        return Vec::new();
    }
    let names: HashMap<u32, String> = c.lists.iter().flat_map(|l| labels(l)).collect();
    let mut out: Vec<Section> = c.cue[4..]
        .as_chunks::<24>()
        .0
        .iter()
        .take(points)
        .filter_map(|p| {
            Some(Section {
                at: f64::from(le32(p, 20)?) / f64::from(c.rate),
                name: names.get(&le32(p, 0)?).cloned().unwrap_or_default(),
            })
        })
        .collect();
    out.sort_by(|a, b| a.at.total_cmp(&b.at));
    out.truncate(SECTIONS);
    out
}

/// The labels in a WAV's `LIST` chunk: the cue point each is for, and it.
fn labels(list: &[u8]) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let Some(mut rest) = list.strip_prefix(b"adtl") else {
        return out;
    };
    while let Some((id, len)) = head(rest) {
        let len = usize::try_from(len).unwrap_or(usize::MAX);
        let end = len.saturating_add(8);
        let body = &rest[8..end.min(rest.len())];
        if id == *b"labl"
            && let Some(cue) = le32(body, 0)
        {
            let text = body[4..].split(|b| *b == 0).next().unwrap_or_default();
            let text = String::from_utf8_lossy(text);
            out.push((cue, text.trim().chars().take(NAME).collect()));
        }
        rest = rest.get(end.saturating_add(len & 1)..).unwrap_or(&[]);
    }
    out
}

// ── a PDF's pages ───────────────────────────────────────────────────────

/// Pages drawn at once, on the whole node.
static DRAWING: Semaphore = Semaphore::const_new(2);
/// The last pages drawn, as PNGs: 64 MB of them.
static DRAWN: Kept<Bytes> = Kept::new(64 << 20);
/// The PDFs last opened: one of the biggest, or several small ones.
static OPENED: Kept<Bytes> = Kept::new(PDF_MAX as usize);

/// What a file's bytes are known by, in its org (whose word it is): its
/// version, else where it is and what it looked like there.
fn content(r: &Resolved, part: &Part, f: &Found) -> String {
    let (space, version) = (r.space_of(part), r.version(part, f));
    if version.is_empty() {
        let at = &part.location;
        format!("{space}/{at}/{} {} {}", f.path, f.size, f.mtime)
    } else {
        format!("{space} {version}")
    }
}

/// A PDF's bytes, read once for all its pages.
async fn pdf(p: &Previews, r: &Resolved, part: &Part, f: &Found) -> Result<Bytes, Without> {
    if media_of(&f.name) != "pdf" {
        return Err(Without(StatusCode::NOT_FOUND, "no-generator"));
    }
    let size = u64::try_from(f.size).unwrap_or(0);
    if size > PDF_MAX {
        return Err(TOO_BIG);
    }
    let key = content(r, part, f);
    if let Some(b) = OPENED.get(&key) {
        return Ok(b);
    }
    let lock = p.sc.lock_for(&format!("pdf {key}"));
    let _one = lock.lock().await;
    if let Some(b) = OPENED.get(&key) {
        return Ok(b);
    }
    let bytes = super::read(&p.catalog, r, part, f, 0, size)
        .await
        .map_err(|e| {
            tracing::info!(share.space = %r.space, error = %e, "a link's PDF could not be read");
            OFFLINE
        })?;
    OPENED.put(key, bytes.len(), bytes.clone());
    Ok(bytes)
}

/// Do something slow with a PDF, off the runtime and few at once.
async fn drawing<T: Send + 'static>(
    pdf: Bytes,
    f: impl FnOnce(PdfDoc) -> Result<T, String> + Send + 'static,
) -> Result<T, Without> {
    let permit = tokio::time::timeout(std::time::Duration::from_secs(2), DRAWING.acquire())
        .await
        .map_err(|_| Without(StatusCode::SERVICE_UNAVAILABLE, "busy"))?
        .map_err(|_| FAILED)?;
    let done = tokio::task::spawn_blocking(move || {
        // Held until the work is done, whoever still waits for it.
        let _permit = permit;
        PdfDoc::open(pdf.to_vec()).and_then(f)
    })
    .await
    .map_err(|e| e.to_string())
    .flatten();
    done.map_err(|e| {
        tracing::warn!(error = %e, "a link's PDF could not be drawn");
        FAILED
    })
}

/// `GET /s/{space}/{token}/pages?part=&path=`: a PDF's pages, by size.
pub(crate) async fn pages(
    UrlPath((space, token)): UrlPath<(String, String)>,
    State(p): State<Previews>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let r = match enter(&p.catalog, &space, &token, &headers).await {
        Ok(r) => r,
        Err(shut) => return shut.into_response(),
    };
    let Some((part, f)) = r.find(q(&query, "part"), q(&query, "path")) else {
        return NOT_HERE.into_response();
    };
    let sizes = match pdf(&p, &r, part, f).await {
        Ok(b) => drawing(b, |d| Ok(sizes(&d))).await,
        Err(without) => Err(without),
    };
    match sizes {
        Ok(sizes) => {
            let pages: Vec<_> = sizes
                .iter()
                .map(|(w, h)| json!({ "w": w, "h": h }))
                .collect();
            private(Json(json!({ "pages": pages })).into_response())
        }
        Err(without) => without.into_response(),
    }
}

/// `GET /s/{space}/{token}/page?part=&path=&n=0&w=900`: a page of a PDF as
/// a PNG, `w` pixels wide.
pub(crate) async fn page(
    UrlPath((space, token)): UrlPath<(String, String)>,
    State(p): State<Previews>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let r = match enter(&p.catalog, &space, &token, &headers).await {
        Ok(r) => r,
        Err(shut) => return shut.into_response(),
    };
    let Some((part, f)) = r.find(q(&query, "part"), q(&query, "path")) else {
        return NOT_HERE.into_response();
    };
    let n = match q(&query, "n") {
        "" => Some(0),
        n => n.parse::<usize>().ok(),
    };
    let Some(n) = n else {
        return NOT_HERE.into_response();
    };
    let w = q(&query, "w").parse::<u32>().unwrap_or(900);
    match picture(
        &p,
        &r,
        part,
        f,
        n,
        [NARROWEST, 480, 800, 1200, 1600, WIDEST]
            .into_iter()
            .find(|&size| size >= w)
            .unwrap_or(WIDEST),
    )
    .await
    {
        Ok(png) => {
            let mut res = private(Response::new(png.into()));
            let h = res.headers_mut();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));
            h.insert(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            );
            res
        }
        Err(without) => without.into_response(),
    }
}

/// Page `n` of a PDF, `w` pixels wide: one drawn before, else drawn now.
async fn picture(
    p: &Previews,
    r: &Resolved,
    part: &Part,
    f: &Found,
    n: usize,
    w: u32,
) -> Result<Bytes, Without> {
    let key = format!("{} {n} {w}", content(r, part, f));
    if let Some(png) = DRAWN.get(&key) {
        return Ok(png);
    }
    let bytes = pdf(p, r, part, f).await?;
    let png = drawing(bytes, move |d| draw(d, n, w))
        .await?
        .ok_or(NOT_HERE)?;
    DRAWN.put(key, png.len(), png.clone());
    Ok(png)
}

/// Each page's width and height, in points.
fn sizes(d: &PdfDoc) -> Vec<(f32, f32)> {
    (0..d.pages()).map(|n| d.size(n)).collect()
}

/// How many pixels a point is, for a page `w` pixels wide (less for one too
/// tall for that).
fn scale((width, height): (f32, f32), w: u32) -> f32 {
    let wide = w as f32 / width.max(1.0);
    wide.min(TALLEST / height.max(1.0))
}

/// Draw page `n`, `w` pixels wide, as a PNG; `None`: there is no such page.
fn draw(mut d: PdfDoc, n: usize, w: u32) -> Result<Option<Bytes>, String> {
    if n >= d.pages() {
        return Ok(None);
    }
    let scale = scale(d.size(n), w);
    let page = d.render(n, scale)?;
    // Pages are drawn on white, so nothing of them is see-through.
    let rgb: Vec<u8> = page
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    let picture = image::RgbImage::from_raw(page.width, page.height, rgb)
        .ok_or("a page of the wrong size")?;
    let mut png = Vec::new();
    picture
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(Some(png.into()))
}

#[cfg(test)]
pub(super) mod tests {
    use std::path::Path;

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use drive_files::{projects, tree};
    use tower::ServiceExt;

    use super::*;

    // ── a sound's sections ──────────────────────────────────────────────

    /// A chunk: its name, its length, its bytes, and one more to be even.
    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend((body.len() as u32).to_le_bytes());
        out.extend(body);
        out.resize(out.len() + body.len() % 2, 0);
        out
    }

    fn fmt(rate: u32) -> Vec<u8> {
        let mut b = vec![1, 0, 1, 0];
        b.extend(rate.to_le_bytes());
        b.extend((rate * 2).to_le_bytes());
        b.extend([2u8, 0, 16, 0]);
        chunk(b"fmt ", &b)
    }

    /// Cue points: their id and the sample each is at.
    fn cue(points: &[(u32, u32)]) -> Vec<u8> {
        let mut b = (points.len() as u32).to_le_bytes().to_vec();
        for (id, at) in points {
            b.extend(id.to_le_bytes());
            b.extend(at.to_le_bytes());
            b.extend(b"data");
            b.extend([0u8; 8]);
            b.extend(at.to_le_bytes());
        }
        chunk(b"cue ", &b)
    }

    /// The labels, and between them a region's length as editors write it.
    fn adtl(names: &[(u32, &str)]) -> Vec<u8> {
        let mut b = b"adtl".to_vec();
        for (id, name) in names {
            let mut region = id.to_le_bytes().to_vec();
            region.extend(9000u32.to_le_bytes());
            region.extend(b"rgn ");
            region.extend([0u8; 8]);
            b.extend(chunk(b"ltxt", &region));
            let mut label = id.to_le_bytes().to_vec();
            label.extend(name.as_bytes());
            label.push(0);
            b.extend(chunk(b"labl", &label));
        }
        chunk(b"LIST", &b)
    }

    fn wav(chunks: &[Vec<u8>]) -> Vec<u8> {
        let body = chunks.concat();
        let mut out = b"RIFF".to_vec();
        out.extend((body.len() as u32 + 4).to_le_bytes());
        out.extend(b"WAVE");
        out.extend(body);
        out
    }

    /// Walk a file in memory; how often it was read, and how far.
    async fn walk(file: &[u8]) -> (Chunks, usize, usize) {
        let reads = Mutex::new((0, 0));
        let read = |from: u64, to: u64| {
            let to = (to as usize).min(file.len());
            let piece = Bytes::copy_from_slice(&file[(from as usize).min(to)..to]);
            let mut seen = reads.lock().unwrap();
            *seen = (seen.0 + 1, seen.1 + piece.len());
            std::future::ready(Ok(piece))
        };
        let c = chunks(file.len() as u64, read).await.unwrap();
        let (times, bytes) = *reads.lock().unwrap();
        (c, times, bytes)
    }

    fn at(at: f64, name: &str) -> Section {
        Section {
            at,
            name: name.into(),
        }
    }

    #[tokio::test]
    async fn a_wavs_markers_are_its_sections_in_order() {
        let file = wav(&[
            chunk(b"bext", &[7; 603]),
            fmt(1000),
            chunk(b"data", &vec![1; 300_001]),
            cue(&[(2, 45_500), (1, 0), (3, 90_000)]),
            chunk(b"LIST", b"INFOISFT\x04\0\0\0abc\0"),
            adtl(&[(1, " Verse "), (2, "Chorus")]),
        ]);
        let (c, times, bytes) = walk(&file).await;
        assert_eq!(
            cues(&c),
            [at(0.0, "Verse"), at(45.5, "Chorus"), at(90.0, "")]
        );
        assert_eq!(times, 2, "its start, and what is after the sound");
        assert!(bytes < 80_000, "the sound is stepped over: {bytes}");
    }

    #[tokio::test]
    async fn a_wav_over_4_gb_says_how_long_its_sound_is_elsewhere() {
        let mut ds64 = 0u64.to_le_bytes().to_vec();
        ds64.extend(200_000u64.to_le_bytes());
        ds64.extend([0u8; 12]);
        let mut data = chunk(b"data", &vec![1; 200_000]);
        data[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut file = wav(&[
            chunk(b"ds64", &ds64),
            fmt(48_000),
            data,
            cue(&[(1, 96_000)]),
            adtl(&[(1, "Bridge")]),
        ]);
        file[..4].copy_from_slice(b"RF64");
        let (c, _, _) = walk(&file).await;
        assert_eq!(cues(&c), [at(2.0, "Bridge")]);
    }

    #[tokio::test]
    async fn a_file_that_is_no_wav_or_is_cut_short_has_what_can_be_read() {
        for file in [
            &b""[..],
            b"RIFF",
            b"ID3\x04 not a wave file",
            b"RIFF\0\0\0\0AVI LIST",
        ] {
            assert_eq!(walk(file).await.0, Chunks::default());
        }
        let whole = wav(&[
            fmt(1000),
            cue(&[(1, 500), (2, 1500)]),
            adtl(&[(1, "Intro")]),
        ]);
        for cut in 0..whole.len() {
            let (c, _, _) = walk(&whole[..cut]).await;
            assert!(cues(&c).len() <= 2, "cut at {cut}");
        }
        // A count larger than the points there are.
        let c = Chunks {
            rate: 10,
            cue: Bytes::from_static(&[255, 255, 255, 255, 1, 2, 3]),
            lists: Vec::new(),
        };
        assert!(cues(&c).is_empty());
        assert!(cues(&Chunks { rate: 0, ..c }).is_empty());
    }

    #[test]
    fn at_most_so_many_sections_with_names_so_long() {
        let points: Vec<(u32, u32)> = (0..300).map(|i| (i, i)).collect();
        let long = "x".repeat(500);
        let c = Chunks {
            rate: 1,
            cue: Bytes::from(cue(&points)[8..].to_vec()),
            lists: vec![Bytes::from(adtl(&[(0, long.as_str())])[8..].to_vec())],
        };
        let all = cues(&c);
        assert_eq!((all.len(), all[199].at), (SECTIONS, 199.0));
        assert_eq!(all[0].name.len(), NAME);
    }

    #[test]
    fn a_waveform_is_columns_of_full_scale_steps() {
        let mut b = drive_sidecars::peaks::Builder::new(1, 1000, None);
        let samples: Vec<f32> = (0..400_000)
            .map(|i| if i % 2 == 0 { 1.0 } else { -0.5 })
            .collect();
        b.push(&samples, 1);
        let w = Waveform::of(&b.finish(), vec![at(1.0, "Verse")]);
        assert_eq!(w.seconds, 400.0);
        assert_eq!((w.lo.len(), w.hi.len()), (COLUMNS, COLUMNS));
        assert!(w.hi.iter().all(|v| *v == 127));
        assert!(w.lo.iter().all(|v| (-64..=-63).contains(v)));
        let v = serde_json::to_value(&w).unwrap();
        assert_eq!(v["sections"], json!([{ "at": 1.0, "name": "Verse" }]));
    }

    // ── what is kept ────────────────────────────────────────────────────

    #[test]
    fn the_last_used_are_kept_up_to_their_weight() {
        let k: Kept<u8> = Kept::new(10);
        k.put("a".into(), 4, 1);
        k.put("b".into(), 4, 2);
        assert_eq!(k.get("a"), Some(1));
        k.put("c".into(), 4, 3);
        assert_eq!(
            (k.get("a"), k.get("b"), k.get("c")),
            (Some(1), None, Some(3))
        );
        k.put("a".into(), 4, 9);
        assert_eq!((k.get("a"), k.get("c")), (Some(9), Some(3)));
        k.put("huge".into(), 11, 0);
        assert_eq!((k.get("huge"), k.get("a")), (None, Some(9)));
    }

    // ── a PDF's pages ───────────────────────────────────────────────────

    /// A PDF of empty pages of these sizes.
    pub(in crate::share) fn blank(pages: &[(u32, u32)]) -> Vec<u8> {
        let kids: Vec<String> = (0..pages.len()).map(|i| format!("{} 0 R", i + 3)).collect();
        let mut objs = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {} >>",
                kids.join(" "),
                pages.len()
            ),
        ];
        objs.extend(pages.iter().map(|(w, h)| {
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {w} {h}] /Resources << >> >>")
        }));
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut starts = Vec::new();
        for (i, o) in objs.iter().enumerate() {
            starts.push(out.len());
            out.extend(format!("{} 0 obj\n{o}\nendobj\n", i + 1).into_bytes());
        }
        let xref = out.len();
        let count = objs.len() + 1;
        out.extend(format!("xref\n0 {count}\n0000000000 65535 f \n").into_bytes());
        for s in starts {
            out.extend(format!("{s:010} 00000 n \n").into_bytes());
        }
        let end = format!("trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n");
        out.extend(end.into_bytes());
        out
    }

    #[test]
    fn a_page_is_a_png_as_wide_as_asked() {
        let open = || PdfDoc::open(blank(&[(612, 792), (300, 400)])).unwrap();
        assert_eq!(sizes(&open()), [(612.0, 792.0), (300.0, 400.0)]);
        let png = draw(open(), 1, 600).unwrap().unwrap();
        let picture = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!(picture.dimensions(), (600, 800));
        assert_eq!(picture.get_pixel(10, 10).0, [255, 255, 255]);
        assert_eq!(draw(open(), 2, 600).unwrap(), None);
    }

    #[test]
    fn a_long_thin_page_is_drawn_no_taller_than_the_tallest() {
        assert_eq!(scale((600.0, 800.0), 900), 1.5);
        assert_eq!(scale((10.0, 14_400.0), 2000), TALLEST / 14_400.0);
        assert_eq!(scale((0.0, 0.0), 200), 200.0);
    }

    // ── the routes ──────────────────────────────────────────────────────

    const SPACE: &str = "looks";
    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    /// Two seconds of a sound, its chorus halfway.
    pub(in crate::share) fn song() -> Vec<u8> {
        wav(&[
            fmt(8000),
            chunk(b"data", &[0x00u8, 0x40].repeat(16_000)),
            cue(&[(1, 8000)]),
            adtl(&[(1, "Chorus")]),
        ])
    }

    /// A node whose Drive tree has "Night Drive", a mix and its score, on a
    /// link of Sam's that lets nothing be downloaded; the part it is.
    async fn node(dir: &Path) -> (Router, String) {
        let opts = crate::Options {
            issuer: Some("http://127.0.0.1:9".into()),
            no_iroh: true,
            no_backfill: true,
            ..Default::default()
        };
        let (app, rooms) = crate::build(dir, Vec::new(), opts).await;
        let blobs = drive_files::storage::StorageConfig::Fs {
            root: dir.join("blobs").to_string_lossy().into_owned(),
        }
        .blobs()
        .unwrap();
        let mut kept = Vec::new();
        for (name, bytes) in [("Mix.wav", song()), ("Score.pdf", blank(&[(300, 400)]))] {
            let size = bytes.len() as u64;
            kept.push((name, size, blobs.put(bytes).await.unwrap()));
        }
        rooms
            .edit(&drive_files::files_doc(SPACE), "t", |d| {
                let folder = tree::mkdir(d, None, "Night Drive").unwrap();
                for (name, size, hash) in &kept {
                    let file = tree::create_file(d, Some(folder), name).unwrap();
                    tree::set_content(d, file, *size, hash).unwrap();
                }
            })
            .await
            .unwrap();
        let part = rooms
            .edit(&drive_files::space_doc(SPACE), "t", |d| {
                let p = projects::add_project(d, "Night Drive", "MusicRecording").unwrap();
                projects::add_share_with(d, TOKEN, &p, &[], "Sam", false, true).unwrap();
                projects::add_part(d, &p, "All", projects::TREE, "Night Drive").unwrap()
            })
            .await
            .unwrap();
        (app, part)
    }

    /// What the node answers about one of the link's files.
    async fn ask(app: &Router, what: &str, file: &str) -> (StatusCode, HeaderMap, Bytes) {
        let url = format!("/s/{SPACE}/{TOKEN}/{what}&path=Night%20Drive%2F{file}");
        let req = Request::get(url).body(Body::empty()).unwrap();
        let (head, body) = app.clone().oneshot(req).await.unwrap().into_parts();
        (
            head.status,
            head.headers,
            to_bytes(body, 1 << 20).await.unwrap(),
        )
    }

    fn json_of(b: &[u8]) -> serde_json::Value {
        serde_json::from_slice(b).unwrap()
    }

    #[tokio::test]
    async fn a_link_shows_what_its_files_sound_and_look_like() {
        let dir = tempfile::tempdir().unwrap();
        let (app, part) = node(dir.path()).await;

        let (s, h, b) = ask(&app, &format!("peaks?part={part}"), "Mix.wav").await;
        let v = json_of(&b);
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(h[header::CACHE_CONTROL], "private, max-age=300");
        assert_eq!(v["seconds"], 2.0);
        assert_eq!((&v["lo"][5], &v["hi"][5]), (&json!(0), &json!(64)));
        assert_eq!(v["sections"], json!([{ "at": 1.0, "name": "Chorus" }]));

        let (s, h, _) = ask(&app, &format!("thumb?part={part}&w=256"), "Mix.wav").await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(h[header::CACHE_CONTROL], "private, max-age=300");

        let (s, _, b) = ask(&app, &format!("pages?part={part}"), "Score.pdf").await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(
            json_of(&b),
            json!({ "pages": [{ "w": 300.0, "h": 400.0 }] })
        );

        let page = format!("page?part={part}&n=0&w=600");
        let (s, h, b) = ask(&app, &page, "Score.pdf").await;
        assert_eq!(
            (s, &h[header::CONTENT_TYPE]),
            (StatusCode::OK, &HeaderValue::from_static("image/png"))
        );
        let picture = image::load_from_memory(&b).unwrap().to_rgb8();
        assert_eq!(picture.width(), 800);
        assert!(picture.height().abs_diff(1067) <= 1);
    }

    #[tokio::test]
    async fn there_is_no_preview_of_what_is_not_there_or_not_of_its_kind() {
        let dir = tempfile::tempdir().unwrap();
        let (app, part) = node(dir.path()).await;
        for (what, file, state) in [
            ("peaks", "Diary.wav", "missing"),
            ("thumb", "Diary.wav", "missing"),
            ("pages", "Diary.pdf", "missing"),
            ("page", "Diary.pdf", "missing"),
            ("page", "Score.pdf&n=1", "missing"),
            ("peaks", "Score.pdf", "no-generator"),
            ("pages", "Mix.wav", "no-generator"),
        ] {
            let (s, h, b) = ask(&app, &format!("{what}?part={part}"), file).await;
            assert_eq!(s, StatusCode::NOT_FOUND, "{what} of {file}");
            assert_eq!(h[header::CACHE_CONTROL], "no-store");
            assert_eq!(json_of(&b)["state"], state, "{what} of {file}");
        }
    }
}
