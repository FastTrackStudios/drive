//! A link's bytes: one file, everything as one zip, or a piece of a file
//! for whoever draws it (peaks, thumbnails, pages).

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::extract::{OriginalUri, Path as UrlPath, Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use drive_files::links::What;
use drive_files::projects::Part;
use drive_files::tree;
use futures::StreamExt;

use super::gate::{self, Shut};
use super::visits::{self, Guest, Sending};
use super::{AT_ONCE, Resolved, enter, media_of};
use crate::catalog::Catalog;
use crate::store::{Found, Store};
use crate::zipstream::{self, Entry, Window};

/// Where a file's bytes are now.
pub(super) enum Got {
    /// On the node, as a blob.
    Blob(String),
    /// On a computer that serves it over iroh.
    Device(drive_proto::Provided, drive_transfer::Source),
}

/// Bring a file's bytes to the node from the best online source; its hash.
pub(super) async fn bring(
    c: &Catalog,
    r: &Resolved,
    part: &Part,
    f: &Found,
) -> Result<Got, &'static str> {
    if part.in_tree() {
        return match r.tree_hash(part, f) {
            Some(hash) if c.blobs.has(hash).await.unwrap_or(false) => {
                Ok(Got::Blob(hash.to_string()))
            }
            _ => Err("this file's bytes are not on the server"),
        };
    }
    if let Some(hash) = r.kept_hash(part, f)
        && c.blobs.has(hash).await.unwrap_or(false)
    {
        return Ok(Got::Blob(hash.to_string()));
    }
    let org = r.space_of(part);
    for (location, path) in copies_on(c, r, part, f).await {
        // Over iroh when that computer serves files that way: streamed,
        // not uploaded whole first (docs/transfer.md).
        if let Some(device) = r.view(part).and_then(|v| v.locations.get(&location)) {
            let ask = drive_proto::Browse::ProvideLocation {
                location: location.clone(),
                path: path.clone(),
            };
            match crate::transfer::provide(&c.rooms, org, device, ask).await {
                Ok(Some((got, src, _))) => {
                    return Ok(Got::Device(got, src));
                }
                Ok(None) => {}
                Err(_) => continue,
            }
        }
    }
    Err("every computer that has this file is off")
}

/// Every location holding the same content whose device is on, as
/// (location, path): storage servers first, then the part's own, then the
/// rest.
async fn copies_on(c: &Catalog, r: &Resolved, part: &Part, f: &Found) -> Vec<(String, String)> {
    let Some(v) = r.view(part) else {
        return Vec::new();
    };
    let copies = if f.sampled.is_empty() {
        Vec::new()
    } else {
        c.rooms
            .store
            .copies(r.space_of(part), &f.sampled, f.size)
            .await
            .unwrap_or_default()
    };
    let mut on: Vec<(u8, String, String)> = copies
        .into_iter()
        .filter_map(|copy| {
            let device = v.locations.get(&copy.location)?;
            let rank = if v.servers.contains(device) {
                0
            } else if copy.location == part.location {
                1
            } else {
                2
            };
            v.online
                .contains(device)
                .then_some((rank, copy.location, copy.path))
        })
        .collect();
    if on.is_empty() && r.on(part, &part.location) {
        on.push((1, part.location.clone(), f.path.clone()));
    }
    on.sort();
    on.into_iter().map(|(_, l, p)| (l, p)).collect()
}

/// Some of a file's bytes (`from..to`, `to` past its end is cut), from
/// wherever it is. For headers, PDFs, text.
pub(crate) async fn read(
    c: &Catalog,
    r: &Resolved,
    part: &Part,
    f: &Found,
    from: u64,
    to: u64,
) -> io::Result<Bytes> {
    match bring(c, r, part, f).await.map_err(io::Error::other)? {
        Got::Blob(hash) => {
            let to = to.min(blob_size(c, &hash).await?);
            if from >= to {
                return Ok(Bytes::new());
            }
            c.blobs
                .read_range(&hash, from, to)
                .await
                .map_err(|e| io::Error::other(e.to_string()))
        }
        Got::Device(got, src) => {
            let to = to.min(got.size);
            if from >= to {
                return Ok(Bytes::new());
            }
            let t = transfers(c)?;
            let mut pieces = std::pin::pin!(t.fetcher.stream(src, from, to - 1));
            let mut out = Vec::new();
            while let Some(piece) = pieces.next().await {
                out.extend_from_slice(&piece?);
            }
            Ok(out.into())
        }
    }
}

async fn blob_size(c: &Catalog, hash: &str) -> io::Result<u64> {
    c.blobs
        .size(hash)
        .await
        .map_err(|e| io::Error::other(e.to_string()))?
        .ok_or_else(|| io::Error::other("the blob is gone"))
}

fn transfers(c: &Catalog) -> io::Result<&Arc<crate::transfer::Transfer>> {
    c.rooms
        .transfer
        .get()
        .ok_or_else(|| io::Error::other("transfers are not running"))
}

// ── one file ────────────────────────────────────────────────────────────

/// `GET /s/{space}/{token}/file?part=&path=[&inline=1]`: one of the link's
/// files, to download, or in place (`inline=1`, for a type that runs
/// nothing) even where downloads are off. With `played=1` the page says that
/// its player was started, and gets nothing back: a player asks for a file's
/// beginning as soon as it is on show, so its requests say nothing.
pub async fn file(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    Query(q): Query<HashMap<String, String>>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let refuse = |s: Shut| gate::refuse(&s, &gate::base(&uri, "/file"), &headers);
    let r = match enter(&c, &space_id, &token, &headers).await {
        Ok(r) => r,
        Err(s) => return refuse(s),
    };
    let asked = |k: &str| q.get(k).map_or("", String::as_str);
    let Some((part, f)) = r.find(asked("part"), asked("path")) else {
        tracing::warn!(share.space = %space_id, "a file outside a link was asked for");
        return refuse(Shut::Missing);
    };
    let inline = crate::wants_inline(&q);
    if !r.link.download && !(inline && crate::shows_inline(tree::mime_of(&f.name))) {
        return refuse(Shut::NoDownloads);
    }
    let guest = Guest::of(&headers);
    if inline && asked("played") == "1" {
        if matches!(media_of(&f.name), "audio" | "video") && visits::person(&headers) {
            visits::note(&c, &space_id, &token, &guest, What::Play, &f.path, "", true).await;
        }
        return StatusCode::NO_CONTENT.into_response();
    }
    if inline && r.link.limit > 0 {
        return gate::quiet(
            (StatusCode::FORBIDDEN, "Use Download for the original file.").into_response(),
        );
    }
    let place = if !inline && method == Method::GET {
        match visits::reserve(&c, &r, &headers).await {
            Ok(place) => place,
            Err(res) => return *res,
        }
    } else {
        None
    };
    let res = match sent(&c, &r, part, f, inline, &headers).await {
        Ok(res) => res,
        Err(s) => return refuse(s),
    };
    let res = guarded(&c, &r.space, &r.link.token, &headers, inline, res);
    if inline {
        return res;
    }
    let sending = Sending {
        place,
        c,
        space: space_id,
        token,
        guest,
        what: What::File,
        path: f.path.clone(),
    };
    if method == Method::GET && res.status().is_success() {
        sending.follow(res)
    } else {
        res
    }
}

/// The answer with a file's bytes, or the range of them asked for.
async fn sent(
    c: &Catalog,
    r: &Resolved,
    part: &Part,
    f: &Found,
    inline: bool,
    headers: &HeaderMap,
) -> Result<Response, Shut> {
    let got = bring(c, r, part, f).await.map_err(|why| {
        tracing::info!(share.space = %r.space, share.why = why, "a link's file cannot be had now");
        Shut::Away
    })?;
    let tag = match &got {
        Got::Blob(hash) => r.validator(hash),
        Got::Device(_, src) => r.validator(&src.hash.to_hex().to_string()),
    };
    let mut request = headers.clone();
    if crate::requested_range(headers, &tag).is_none() {
        request.remove(header::RANGE);
    }
    request.remove(header::IF_RANGE);
    let res = match got {
        Got::Blob(hash) => {
            let mut query = HashMap::from([("name".to_string(), f.name.clone())]);
            if inline {
                query.insert("inline".to_string(), "1".to_string());
            }
            let blobs = State(c.blobs.clone());
            crate::get_blob_ranged(UrlPath(hash), Query(query), request, blobs)
                .await
                .map_err(|_| Shut::Broken)?
        }
        Got::Device(got, src) => {
            let t = c.rooms.transfer.get().ok_or(Shut::Away)?;
            let reply = crate::transfer::Reply {
                name: f.name.clone(),
                cache: None,
                inline,
            };
            crate::transfer::respond(t, &got, src, &request, reply)
        }
    };
    Ok(gate::quiet(crate::with_validator(res, &tag)))
}

// ── the zip ─────────────────────────────────────────────────────────────

/// What goes into a zip, decided before its first byte.
struct Plan {
    entries: Vec<Entry>,
    /// Index in the link's files of each entry; `None`: MISSING.txt.
    sources: Vec<Option<usize>>,
    /// MISSING.txt: the files that cannot be had now.
    note: Option<Bytes>,
    missing: usize,
}

/// `GET /s/{space}/{token}/zip[?pick=PART:PATH]*`: everything reachable, or
/// only what was picked, as one zip (stored, not compressed: audio does not
/// shrink), streamed as each file arrives.
///
/// Which files go in is decided before the first byte, from what can be had
/// now ([`Resolved::reachable`]); the rest are named in `MISSING.txt`. So the
/// zip's length is known and sent as `Content-Length` (drive#287). Each file
/// is read in pieces (a blob from the node's store, a stream from a
/// computer), never whole; one that cannot be had after all, or fails or
/// changes size mid-way, cuts the body off with an error, so the download
/// fails rather than ends as a finished-looking zip with a file short.
pub async fn zip(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    RawQuery(query): RawQuery,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let refuse = |s: Shut| gate::refuse(&s, &gate::base(&uri, "/zip"), &headers);
    let mut r = match enter(&c, &space_id, &token, &headers).await {
        Ok(r) => r,
        Err(s) => return refuse(s),
    };
    if !r.link.download {
        return refuse(Shut::NoDownloads);
    }
    let picks = picks(query.as_deref().unwrap_or(""));
    if !picks.is_empty() {
        r.files
            .retain(|(p, f)| picks.contains(&(p.id.clone(), f.path.clone())));
        if r.files.is_empty() {
            return refuse(Shut::Missing);
        }
    }
    // Discovery order isn't part of the archive. Stabilize both the ZIP
    // entries and MISSING.txt across independent requests.
    r.files
        .sort_by(|(a, f), (b, g)| (&a.label, &f.path, &a.id).cmp(&(&b.label, &g.path, &b.id)));
    let place = match visits::reserve(&c, &r, &headers).await {
        Ok(place) => place,
        Err(res) => return *res,
    };
    let plan = plan(&c, &r).await;
    let hashes = hashes(&c, &r, &plan).await;
    tracing::info!(
        share.space = %space_id,
        zip.files = plan.entries.len(),
        zip.missing = plan.missing,
        zip.bytes = zipstream::len(&plan.entries),
        "a link's zip is sent"
    );
    let sending = Sending {
        place,
        c: c.clone(),
        space: space_id,
        token,
        guest: Guest::of(&headers),
        what: What::Zip,
        path: String::new(),
    };
    let res = gate::quiet(archive(&c, r, plan, hashes, &headers).await);
    let res = guarded(&c, &sending.space, &sending.token, &headers, false, res);
    sending.follow(res)
}

/// The files picked in a query: each `pick=PART:PATH`, percent-encoded.
fn picks(query: &str) -> HashSet<(String, String)> {
    query
        .split('&')
        .filter_map(|kv| kv.strip_prefix("pick="))
        .filter_map(|v| {
            let v = crate::path_segment(&v.replace('+', " ")).ok()?;
            let (part, path) = v.split_once(':')?;
            Some((part.to_string(), path.to_string()))
        })
        .collect()
}

async fn plan(c: &Catalog, r: &Resolved) -> Plan {
    let mut taken = HashSet::new();
    let asks: Vec<_> = r.files.iter().map(|(p, f)| r.reachable(c, p, f)).collect();
    let reachable: Vec<bool> = futures::stream::iter(asks)
        .buffered(AT_ONCE)
        .collect()
        .await;
    let (mut entries, mut sources, mut missing) = (Vec::new(), Vec::new(), Vec::new());
    for (i, ((part, f), ok)) in r.files.iter().zip(reachable).enumerate() {
        let name = unlike(entry_name(part, f), &mut taken);
        if ok {
            entries.push(Entry {
                name,
                size: u64::try_from(f.size).unwrap_or(0),
            });
            sources.push(Some(i));
        } else {
            missing.push(name);
        }
    }
    let note = (!missing.is_empty()).then(|| {
        Bytes::from(format!(
            "These files are on a computer that was off when this zip was made. Download again later for them.\n\n{}\n",
            missing.join("\n")
        ))
    });
    if let Some(note) = &note {
        entries.push(Entry {
            name: unlike("MISSING.txt".into(), &mut taken),
            size: note.len() as u64,
        });
        sources.push(None);
    }
    Plan {
        entries,
        sources,
        note,
        missing: missing.len(),
    }
}

/// A file's path in the zip: in a folder named as its part, or by itself.
fn entry_name(part: &Part, f: &Found) -> String {
    let label = (!part.label.is_empty()).then(|| safe_piece(&part.label));
    let path = part
        .relative(&f.path)
        .split('/')
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .map(safe_piece);
    label.into_iter().chain(path).collect::<Vec<_>>().join("/")
}

fn safe_piece(s: &str) -> String {
    let cleaned = s.replace(['/', '\\', '\0'], "_");
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "_".into()
    } else {
        trimmed.into()
    }
}

/// `name`, or `name (2)`, … when it is taken: two files of one name (in any
/// case, as disks compare them) never land on each other.
fn unlike(name: String, taken: &mut HashSet<String>) -> String {
    if taken.insert(name.to_lowercase()) {
        return name;
    }
    let at = name.rfind('/').map_or(0, |i| i + 1);
    let dot = match name[at..].rfind('.') {
        Some(i) if i > 0 => at + i,
        _ => name.len(),
    };
    let (stem, ext) = name.split_at(dot);
    let mut n = 2;
    loop {
        let next = format!("{stem} ({n}){ext}");
        if taken.insert(next.to_lowercase()) {
            return next;
        }
        n += 1;
    }
}

/// The content hash of every entry; `None` when one is not known.
///
/// A kept record can outlive the local blob. In that case `bring` may fall
/// back to a device whose bytes we cannot identify in advance.
async fn hashes(c: &Catalog, r: &Resolved, plan: &Plan) -> Option<Vec<String>> {
    let mut known = Vec::with_capacity(plan.entries.len());
    for source in &plan.sources {
        let Some(i) = source else {
            known.push(drive_files::hash::of_bytes(plan.note.as_ref()?));
            continue;
        };
        let (part, f) = &r.files[*i];
        let hash = match r.tree_hash(part, f) {
            Some(hash) => hash,
            None => {
                let kept = r.kept_hash(part, f)?;
                c.blobs.has(kept).await.unwrap_or(false).then_some(kept)?
            }
        };
        known.push(hash.to_string());
    }
    Some(known)
}

// Only a full content hash identifies the bytes. An online device's
// sampled index entry alone cannot safely validate a resumed archive.
fn archive_tag(entries: &[Entry], hashes: &[String]) -> String {
    let mut tag = blake3::Hasher::new();
    tag.update(b"drive-stored-zip64-v1");
    for (entry, hash) in entries.iter().zip(hashes) {
        tag.update(&(entry.name.len() as u64).to_le_bytes());
        tag.update(entry.name.as_bytes());
        tag.update(&entry.size.to_le_bytes());
        tag.update(&(hash.len() as u64).to_le_bytes());
        tag.update(hash.as_bytes());
    }
    format!("\"{}\"", tag.finalize().to_hex())
}

/// Which bytes of a zip a request gets.
enum Cut {
    Whole,
    /// `start..=end`, the entries before it known by their CRCs.
    Part {
        start: u64,
        end: u64,
        crcs: Vec<u32>,
    },
    /// Past its end.
    Beyond,
}

/// The range asked for of a zip `tag` names, when it can be made without
/// reading the files before it.
async fn cut(store: &Store, plan: &Plan, hashes: &[String], tag: &str, headers: &HeaderMap) -> Cut {
    let Some(range) = crate::requested_range(headers, tag) else {
        return Cut::Whole;
    };
    let Some((start, end)) = crate::byte_range(range, zipstream::len(&plan.entries)) else {
        return Cut::Beyond;
    };
    let skipped = zipstream::completed_before(&plan.entries, start);
    let files = skipped.min(plan.entries.len() - usize::from(plan.note.is_some()));
    let Some(mut crcs) = resume(store, hashes, files).await else {
        return Cut::Whole;
    };
    if skipped > files
        && let Some(bytes) = &plan.note
    {
        crcs.push(crc32fast::hash(bytes));
    }
    Cut::Part { start, end, crcs }
}

async fn resume(store: &Store, hashes: &[String], count: usize) -> Option<Vec<u32>> {
    let mut crcs = Vec::with_capacity(count);
    for hash in &hashes[..count] {
        match store.zip_crc(hash).await {
            Ok(Some(crc)) => crcs.push(crc),
            Ok(None) => return None,
            Err(e) => {
                tracing::warn!(error = %e, "zip CRC lookup failed; starting over");
                return None;
            }
        }
    }
    Some(crcs)
}

/// The answer with a zip, or the range of it asked for.
async fn archive(
    c: &Catalog,
    r: Resolved,
    plan: Plan,
    hashes: Option<Vec<String>>,
    headers: &HeaderMap,
) -> Response {
    let len = zipstream::len(&plan.entries);
    let tag = hashes
        .as_ref()
        .map(|h| r.validator(&archive_tag(&plan.entries, h)));
    let cut = match (&tag, &hashes) {
        (Some(tag), Some(hashes)) => cut(&c.rooms.store, &plan, hashes, tag, headers).await,
        _ => Cut::Whole,
    };
    let (status, span, window) = match cut {
        Cut::Whole => (StatusCode::OK, None, Window::full(len)),
        Cut::Part { start, end, crcs } => (
            StatusCode::PARTIAL_CONTENT,
            Some(format!("bytes {start}-{end}/{len}")),
            Window {
                start,
                end: end + 1,
                crcs,
            },
        ),
        Cut::Beyond => (
            StatusCode::RANGE_NOT_SATISFIABLE,
            Some(format!("bytes */{len}")),
            Window::full(0),
        ),
    };
    let sends = window.end - window.start;
    let name = format!("{}.zip", safe_piece(&r.title));
    let body = match status {
        StatusCode::RANGE_NOT_SATISFIABLE => Body::empty(),
        _ => zip_body(c, r, plan, hashes, window),
    };
    let mut res = Response::new(body);
    *res.status_mut() = status;
    let h = res.headers_mut();
    if status != StatusCode::RANGE_NOT_SATISFIABLE {
        crate::file_headers(h, &name, false);
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/zip"),
        );
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(sends));
    }
    if let Some(v) = span.and_then(|s| HeaderValue::from_str(&s).ok()) {
        h.insert(header::CONTENT_RANGE, v);
    }
    match tag {
        Some(tag) => crate::with_validator(res, &tag),
        None => res,
    }
}

/// A zip's bytes: each file read as the zip reaches it, and its CRC
/// remembered for a download that goes on later.
fn zip_body(
    c: &Catalog,
    r: Resolved,
    plan: Plan,
    hashes: Option<Vec<String>>,
    window: Window,
) -> Body {
    let (c, r) = (c.clone(), Arc::new(r));
    let sizes: Vec<u64> = plan.entries.iter().map(|e| e.size).collect();
    let (sources, note) = (plan.sources, plan.note);
    let body = zipstream::recording(plan.entries, window, move |i| {
        let (c, r, note, size) = (c.clone(), r.clone(), note.clone(), sizes[i]);
        let source = sources[i];
        let expected = hashes.as_ref().map(|list| list[i].clone());
        async move {
            let (hash, pieces) = match source {
                None => (None, futures::stream::iter(note.map(Ok)).boxed()),
                Some(at) => {
                    let (part, f) = &r.files[at];
                    let (hash, pieces) = open(&c, &r, part, f, size).await?;
                    if expected.is_some_and(|h| h != hash) {
                        return Err(io::Error::other("zip source changed since planning"));
                    }
                    if size == 0 && hash != drive_files::hash::of_bytes(&[]) {
                        return Err(io::Error::other("empty file has the wrong hash"));
                    }
                    (Some(hash), pieces)
                }
            };
            Ok((pieces, move |crc| async move {
                if let Some(hash) = hash
                    && let Err(e) = c.rooms.store.remember_crc(hash, crc).await
                {
                    tracing::warn!(error = %e, "could not keep a zip entry's CRC for resume");
                }
            }))
        }
    });
    Body::from_stream(body)
}

type Pieces = futures::stream::BoxStream<'static, io::Result<Bytes>>;

/// A file of the zip as a stream of pieces, `size` bytes as its entry says;
/// an error when it cannot be had or is not that size now.
async fn open(
    c: &Catalog,
    r: &Resolved,
    part: &Part,
    f: &Found,
    size: u64,
) -> io::Result<(String, Pieces)> {
    let changed = |now: u64| {
        io::Error::other(format!(
            "{} is {now} bytes now, not the {size} the zip was sized for",
            f.path
        ))
    };
    match bring(c, r, part, f).await.map_err(io::Error::other)? {
        Got::Blob(hash) => {
            let now = blob_size(c, &hash).await?;
            if now != size {
                return Err(changed(now));
            }
            let pieces = crate::checked_pieces(c.blobs.clone(), hash.clone(), size).boxed();
            Ok((hash, pieces))
        }
        Got::Device(got, src) => {
            if got.size != size {
                return Err(changed(got.size));
            }
            if size == 0 {
                return Ok((got.hash, futures::stream::empty().boxed()));
            }
            let t = transfers(c)?;
            let pieces = t.fetcher.stream(src.clone(), 0, size - 1);
            Ok((got.hash, pieces.boxed()))
        }
    }
}

fn guarded(
    c: &Catalog,
    space: &str,
    token: &str,
    h: &HeaderMap,
    inline: bool,
    res: Response,
) -> Response {
    let (rooms, space, token, headers) = (
        c.rooms.clone(),
        space.to_owned(),
        token.to_owned(),
        h.clone(),
    );
    super::stream::guarded(res, move || {
        let (rooms, space, token, headers) =
            (rooms.clone(), space.clone(), token.clone(), headers.clone());
        async move {
            let Some((link, used)) = super::link_of(&rooms, &space, &token).await else {
                return false;
            };
            (link.download || inline)
                && gate::check(&link, used, drive_files::now_ms(), &headers).is_ok()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(path: &str) -> Found {
        Found::from_row("desk".into(), path.into(), false, 1, 1, String::new())
    }

    #[test]
    fn a_files_name_in_the_zip_is_its_folder_and_its_own() {
        let part = |label: &str, path: &str| Part {
            label: label.into(),
            path: path.into(),
            ..Part::default()
        };
        let name = |p: Part, path: &str| entry_name(&p, &found(path));
        let mixes = "Night Drive/Mixes";
        assert_eq!(
            name(part("Mixes", mixes), "Night Drive/Mixes/v1/a.wav"),
            "Mixes/v1/a.wav"
        );
        let one = "Night Drive/Mixes/a.wav";
        assert_eq!(name(part("", one), one), "a.wav");
        assert_eq!(name(part("A/B", mixes), one), "A_B/a.wav");
    }

    #[test]
    fn two_files_of_one_name_are_both_in_the_zip() {
        let mut taken = HashSet::new();
        let mut named = |n: &str| unlike(n.to_string(), &mut taken);
        assert_eq!(named("Mix.wav"), "Mix.wav");
        assert_eq!(named("Mix.wav"), "Mix (2).wav");
        assert_eq!(named("mix.WAV"), "mix (3).WAV");
        assert_eq!(named("v1.2/Mix"), "v1.2/Mix");
        assert_eq!(named("v1.2/Mix"), "v1.2/Mix (2)");
        assert_eq!(named(".notes"), ".notes");
        assert_eq!(named(".notes"), ".notes (2)");
    }

    #[test]
    fn picks_are_read_from_the_query() {
        let p = picks("pick=f:Mixes%2FMix%20v2.wav&x=1&pick=f2:a%3Ab.wav&pick=none");
        let want = [("f", "Mixes/Mix v2.wav"), ("f2", "a:b.wav")];
        assert_eq!(p.len(), 2);
        assert!(
            want.iter()
                .all(|(a, b)| p.contains(&(a.to_string(), b.to_string())))
        );
    }
}
