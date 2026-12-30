//! Links: `/s/{space}/{token}` shows whoever holds one what they were sent
//! (a file, a folder, a project's files) and lets them play it, download
//! it, write notes on it and approve it, as the link allows.
//!
//! A link is in the org's links document ([`drive_files::links`]), or is a
//! share of its registry from before ([`drive_files::projects::Share`]).
//! Every route of a link opens it with [`enter`]: where it stands (it may
//! have run out, been used up or been taken back) and its password first
//! ([`gate`]), then its files. What its holder does is written down for
//! the org ([`visits`]); the org's own side is in [`out`].
//!
//! Nothing is uploaded ahead of time: what is not kept available travels
//! from the computer that has it, through the node, when it is asked for.
//!
//! A part of the org's Drive tree (`location == TREE`: a folder, or one
//! file) offers the tree's files under its path, by their tree paths
//! (`Studio/Songs/Know Me/chart.kf`); their bytes are the node's blobs,
//! by each file's tree hash.

pub(crate) mod album;
mod gate;
pub(crate) mod notes;
mod only_on;
pub mod out;
mod page;
pub(crate) mod preview;
mod ready;
mod send;
pub use only_on::only_on;
pub use ready::{Preparing, ready};
pub(crate) mod stream;
#[cfg(test)]
mod tests;
mod visits;

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};

use axum::extract::{Form, OriginalUri, Path as UrlPath, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use drive_files::links::{self, Link, Scope, Spot, What};
use drive_files::placement::Role;
use drive_files::projects::{self, Available, Part, Project};
use drive_files::{space, tree};
use drive_spine::comments::Target;
use drive_spine::kinds::Kinds;
use futures::StreamExt;
use serde_json::{Value, json};

use crate::catalog::Catalog;
use crate::rooms::Rooms;
use crate::store::Found;
use gate::Shut;
use visits::Guest;

pub(crate) use send::read;
pub use send::{file, zip};

/// How many of a link's files are looked at at once.
const AT_ONCE: usize = 16;

/// A link, opened: what it is called and every file it offers.
pub(crate) struct Resolved {
    pub link: Link,
    /// The link's org.
    pub space: String,
    /// What the recipient sees it called.
    pub title: String,
    /// The folders it offers: a project's parts, or one for each file or
    /// folder sent (`f`, then `f2`, … for later versions).
    pub parts: Vec<Part>,
    pub files: Vec<(Part, Found)>,
    /// The project, for a link to one.
    project: Option<Project>,
    /// Its finished downloads so far, when it is good for only so many.
    used: i64,
    /// The Drive-tree files among `files`, by (org, tree path).
    tree: HashMap<(String, String), TreeFile>,
    /// Each org whose locations hold parts (the link's own, and those that
    /// lend its project folders): what the link needs to know of it.
    spaces: HashMap<String, SpaceView>,
}

/// What serving a Drive-tree file needs: its bytes' hash (a blob of the
/// node's) and its tree id (where its comments are).
struct TreeFile {
    hash: String,
    id: String,
}

/// One org's side of a link.
#[derive(Default)]
struct SpaceView {
    /// location id → its device.
    locations: HashMap<String, String>,
    /// location id → path → its record, for files kept available.
    available: HashMap<String, HashMap<String, Available>>,
    /// Devices whose agent is connected.
    online: Vec<String>,
    /// Storage-server devices.
    servers: Vec<String>,
}

/// The link a token names, from the org's links or its registry's shares,
/// and how many finished downloads it has had (counted only for one that is
/// good for so many).
pub(crate) async fn link_of(rooms: &Rooms, org: &str, token: &str) -> Option<(Link, i64)> {
    if rooms.endings.blocked(stream::Kind::File, org, token) {
        return None;
    }
    let kept = rooms
        .peek(&links::links_doc(org), |d| {
            let l = links::link(d, token)?;
            let used = if l.limit > 0 {
                links::activity(d, token).downloads
            } else {
                0
            };
            Some((l, used))
        })
        .await;
    if let Some((mut l, used)) = kept {
        l.by = display_name(&l.by);
        return Some((l, used));
    }
    rooms
        .peek(&drive_files::space_doc(org), |d| {
            let mut l = Link::from(projects::share(d, token)?);
            // Old shares were also made in a computer's name: nobody's.
            let device = space::devices(d)
                .iter()
                .any(|x| x.id == l.by || x.name == l.by);
            l.by = if device {
                String::new()
            } else {
                display_name(&l.by)
            };
            Some((l, 0))
        })
        .await
}

/// Who someone is, for people outside the org: a name, without the address
/// it came with (`Sam <sam@example.com>` and `sam@example.com` are `Sam` and
/// `sam`).
pub(crate) fn display_name(raw: &str) -> String {
    let name = raw.split(['<', '@']).next().unwrap_or("").trim();
    name.chars().take(80).collect()
}

/// Opens a link for a request: resolves it and checks its state and password.
pub(crate) async fn enter(
    c: &Catalog,
    space: &str,
    token: &str,
    headers: &HeaderMap,
) -> Result<Resolved, Shut> {
    if c.rooms.endings.blocked(stream::Kind::File, space, token) {
        return Err(Shut::TakenBack { by: String::new() });
    }
    let Some((link, used)) = link_of(&c.rooms, space, token).await else {
        tracing::warn!(share.space = %space, "a link that does not exist was asked for");
        return Err(Shut::Missing);
    };
    gate::check(&link, used, drive_files::now_ms(), headers).inspect_err(
        |s| tracing::info!(share.space = %space, share.shut = ?s.status(), "a link that does not open was asked for"),
    )?;
    resolve(c, space, link, used).await
}

/// What a link is called: as it was sent, else its project's name, else the
/// file's or folder's.
fn title_of(link: &Link, project: Option<&str>) -> String {
    [link.title.as_str(), project.unwrap_or(""), link.at.name()]
        .into_iter()
        .find(|t| !t.trim().is_empty())
        .unwrap_or("Files")
        .to_string()
}

async fn resolve(c: &Catalog, org: &str, link: Link, used: i64) -> Result<Resolved, Shut> {
    let project = match link.scope {
        Scope::Project => Some(
            project_of(c, org, &link.project)
                .await
                .ok_or(Shut::Missing)?,
        ),
        Scope::Path | Scope::Tree => None,
    };
    let mut r = Resolved {
        title: title_of(&link, project.as_ref().map(|p| p.name.as_str())),
        parts: match &project {
            Some(p) => p.parts.clone(),
            None => spot_parts(&link),
        },
        link,
        space: org.to_string(),
        files: Vec::new(),
        project,
        used,
        tree: HashMap::new(),
        spaces: HashMap::new(),
    };
    list(c, &mut r).await?;
    Ok(r)
}

/// A project, with the parts a link to it may offer: a part in another
/// org's location only when that org lends it to this project (drive#52).
async fn project_of(c: &Catalog, org: &str, id: &str) -> Option<Project> {
    let mut project = c
        .rooms
        .peek(&drive_files::space_doc(org), projects::projects)
        .await
        .into_iter()
        .find(|p| p.id == id)?;
    let mut lent = HashMap::new();
    let mut offered = Vec::new();
    for part in std::mem::take(&mut project.parts) {
        let theirs = part.space_in(org).to_string();
        if theirs != org {
            if !lent.contains_key(&theirs) {
                let l = c
                    .rooms
                    .peek(&drive_files::space_doc(&theirs), projects::lends)
                    .await;
                lent.insert(theirs.clone(), l);
            }
            let ok = lent[&theirs]
                .iter()
                .any(|l| l.org == org && l.matches(&theirs, &project, &part));
            if !ok {
                continue;
            }
        }
        offered.push(part);
    }
    project.parts = offered;
    Some(project)
}

/// A part for each file or folder a link offers by itself.
fn spot_parts(link: &Link) -> Vec<Part> {
    let part = |(i, spot): (usize, &Spot)| Part {
        id: match i {
            0 => "f".to_string(),
            _ => format!("f{}", i + 1),
        },
        label: spot.name().to_string(),
        location: spot.location.clone(),
        path: spot.path.trim_matches('/').to_string(),
        ..Part::default()
    };
    link.spots()
        .into_iter()
        .enumerate()
        .filter(|(_, spot)| Link::may_offer(spot))
        .map(part)
        .collect()
}

/// Lists every file of the link's parts that is of its kinds. A file inside
/// two parts (Mixes inside the song's folder) is listed once, under the most
/// specific one.
async fn list(c: &Catalog, r: &mut Resolved) -> Result<(), Shut> {
    let kinds = c
        .rooms
        .peek(&drive_spine::spine_doc(&r.space), Kinds::load)
        .await;
    let allowed: Vec<String> = r
        .link
        .kinds
        .iter()
        .flat_map(|k| kinds.family(k).into_iter().map(|x| x.id.clone()))
        .collect();
    let mut order: Vec<usize> = (0..r.parts.len()).collect();
    order.sort_by_key(|i| Reverse(r.parts[*i].path.len()));
    let mut seen = HashSet::new();
    for i in order {
        let theirs = r.parts[i].space_in(&r.space).to_string();
        if !r.spaces.contains_key(&theirs) {
            r.spaces.insert(theirs.clone(), view(c, &theirs).await);
        }
        let bound = r.link.tree_ids.get(&r.parts[i].path);
        let found = found_in(c, &theirs, &mut r.parts[i], bound).await?;
        // A file sent by itself is in no folder of the link's.
        if r.project.is_none() && found.iter().any(|(f, _)| f.path == r.parts[i].path) {
            r.parts[i].label.clear();
        }
        for (f, t) in found {
            let fits =
                r.link.kinds.is_empty() || allowed.contains(&kinds.of_file(&f.name, false).id);
            if !fits || !seen.insert((theirs.clone(), f.location.clone(), f.path.clone())) {
                continue;
            }
            if let Some(t) = t {
                r.tree.insert((theirs.clone(), f.path.clone()), t);
            }
            r.files.push((r.parts[i].clone(), f));
        }
    }
    Ok(())
}

/// The files of a part of `org`'s, and how to serve each that is of its
/// Drive tree.
async fn found_in(
    c: &Catalog,
    org: &str,
    part: &mut Part,
    bound: Option<&String>,
) -> Result<Vec<(Found, Option<TreeFile>)>, Shut> {
    if part.in_tree() {
        let files = tree_part(c, org, part, bound).await;
        return Ok(files.into_iter().map(|(f, t)| (f, Some(t))).collect());
    }
    let files = c.rooms.store.under(org, &part.location, &part.path).await;
    match files {
        Ok(files) => Ok(files.into_iter().map(|f| (f, None)).collect()),
        Err(e) => {
            tracing::warn!(share.space = %org, error = %e, "a link's files could not be listed");
            Err(Shut::Broken)
        }
    }
}

/// A tree part's files: what the link lists, and how to serve each. A
/// file with no bytes yet (or a page, whose text is not a blob) is left
/// out.
async fn tree_part(
    c: &Catalog,
    org: &str,
    part: &mut Part,
    bound: Option<&String>,
) -> Vec<(Found, TreeFile)> {
    c.rooms
        .peek(&drive_files::files_doc(org), |d| {
            if let Some(bound) = bound {
                let Some(id) = tree::parse_id(bound) else {
                    return Vec::new();
                };
                if tree::entry(d, id).is_none() || tree::in_trash(d, id) {
                    return Vec::new();
                }
                let path = tree::path_of(d, id);
                if tree::resolve(d, &path).flatten().is_none_or(|e| e.id != id) {
                    return Vec::new();
                }
                part.path = path;
            }
            tree::files_under(d, &part.path)
        })
        .await
        .into_iter()
        .filter(|(_, e)| !e.hash.is_empty())
        .map(|(path, e)| {
            let found = Found::from_row(
                projects::TREE.to_string(),
                path,
                false,
                i64::try_from(e.size).unwrap_or(i64::MAX),
                e.mtime,
                String::new(),
            );
            let id = tree::id_string(e.id);
            (found, TreeFile { hash: e.hash, id })
        })
        .collect()
}

async fn view(c: &Catalog, org: &str) -> SpaceView {
    let mut v = c
        .rooms
        .read(&drive_files::space_doc(org), |d| {
            let locations: HashMap<String, String> = space::locations(d)
                .into_iter()
                .map(|l| (l.id, l.device))
                .collect();
            let available: HashMap<String, HashMap<String, Available>> = locations
                .keys()
                .map(|l| (l.clone(), projects::available(d, l)))
                .collect();
            let servers = space::devices(d)
                .into_iter()
                .filter(|x| Role::of(&x.roles) == Role::StorageServer)
                .map(|x| x.id)
                .collect();
            SpaceView {
                locations,
                available,

                online: Vec::new(),
                servers,
            }
        })
        .await;
    v.online = c.rooms.agents_online(org).await;
    v
}

impl Resolved {
    /// The org whose location a part is in.
    pub(crate) fn space_of<'a>(&'a self, part: &'a Part) -> &'a str {
        part.space_in(&self.space)
    }

    /// A file the link offers, by its part and its path.
    pub(crate) fn find(&self, part: &str, path: &str) -> Option<&(Part, Found)> {
        self.files
            .iter()
            .find(|(p, f)| p.id == part && f.path == path)
    }

    /// A Drive-tree file of the link; `None` for a location's.
    fn tree_file(&self, part: &Part, f: &Found) -> Option<&TreeFile> {
        if !part.in_tree() {
            return None;
        }
        self.tree
            .get(&(self.space_of(part).to_string(), f.path.clone()))
    }

    /// Where a file's notes are: a tree file's by its tree id (as the
    /// Drive app keeps them), a location's by its path.
    pub(crate) fn target(&self, part: &Part, f: &Found) -> Target {
        match self.tree_file(part, f) {
            Some(t) => Target::File(t.id.clone()),
            None => Target::Indexed {
                location: part.location.clone(),
                path: f.path.clone(),
            },
        }
    }

    /// A Drive-tree file's blob.
    pub(crate) fn tree_hash(&self, part: &Part, f: &Found) -> Option<&str> {
        self.tree_file(part, f).map(|t| t.hash.as_str())
    }

    /// The blob of a file kept available on the node.
    pub(crate) fn kept_hash(&self, part: &Part, f: &Found) -> Option<&str> {
        self.kept(part, f).map(|a| a.hash.as_str())
    }

    /// Which bytes a file has now: its sampled hash, or its tree hash.
    pub(crate) fn version(&self, part: &Part, f: &Found) -> String {
        self.tree_hash(part, f)
            .unwrap_or(f.sampled.as_str())
            .to_string()
    }

    /// Where a file sent by itself stands among the versions sent on the
    /// link: its number, from 1, and how many there are.
    pub(crate) fn stack(&self, part: &Part, f: &Found) -> Option<(usize, usize)> {
        let spots = self.link.spots();
        if spots.len() < 2 || part.path != f.path {
            return None;
        }
        let n = if part.id == "f" {
            1
        } else {
            part.id.strip_prefix('f')?.parse::<usize>().ok()?
        };
        (n > 0 && n <= spots.len()).then_some((n, spots.len()))
    }

    fn view(&self, part: &Part) -> Option<&SpaceView> {
        self.spaces.get(self.space_of(part))
    }

    fn kept(&self, part: &Part, f: &Found) -> Option<&Available> {
        self.view(part)?
            .available
            .get(&part.location)?
            .get(&f.path)
            .filter(|a| a.size == f.size && a.mtime == f.mtime)
    }

    fn on(&self, part: &Part, location: &str) -> bool {
        self.view(part).is_some_and(|v| {
            v.locations
                .get(location)
                .is_some_and(|dev| v.online.contains(dev))
        })
    }

    /// Whether a file can be had now: kept available, or some computer
    /// with a copy (its own, a storage server's mirror, …) is on.
    pub(crate) async fn reachable(&self, c: &Catalog, part: &Part, f: &Found) -> bool {
        if part.in_tree() {
            return match self.tree_hash(part, f) {
                Some(hash) => c.blobs.has(hash).await.unwrap_or(false),
                None => false,
            };
        }
        if self.kept(part, f).is_some() || self.on(part, &part.location) {
            return true;
        }
        if f.sampled.is_empty() {
            return false;
        }
        c.rooms
            .store
            .copies(self.space_of(part), &f.sampled, f.size)
            .await
            .unwrap_or_default()
            .iter()
            .any(|x| self.on(part, &x.location))
    }

    /// A file's folder inside the link: a project's part first, then the
    /// folders under it; `""` at the top.
    fn folder(&self, part: &Part, f: &Found) -> String {
        let rel = part.relative(&f.path);
        let dir = rel.rsplit_once('/').map_or("", |(dir, _)| dir);
        let label = if self.project.is_some() || self.parts.len() > 1 {
            part.label.as_str()
        } else {
            ""
        };
        match (label, dir) {
            ("", dir) => dir.to_string(),
            (label, "") => label.to_string(),
            (label, dir) => format!("{label}/{dir}"),
        }
    }
}

/// What a file is shown as: `audio`, `video`, `image`, `pdf`, `text`, else
/// `other`. The first two and `text` are what a browser is given in place
/// ([`crate::shows_inline`]); a picture it cannot show has a thumbnail.
pub(crate) fn media_of(name: &str) -> &'static str {
    let mime = tree::mime_of(name);
    match mime.split_once('/') {
        Some(("audio", _)) => "audio",
        Some(("video", _)) => "video",
        Some(("image", _)) => "image",
        _ if mime == "application/pdf" => "pdf",
        _ if mime == "text/plain" => "text",
        _ => match drive_sidecars::generator_for(name) {
            Some(drive_sidecars::Generator::Image) => "image",
            _ => "other",
        },
    }
}

/// The same revision has a stable name for the lifetime of a link.
fn revision(link: &str, value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let mut h = blake3::Hasher::new_derive_key("drive link revision v1");
    h.update(link.as_bytes());
    h.update(&[0]);
    h.update(value.as_bytes());
    h.finalize().to_hex().to_string()
}

impl Resolved {
    fn validator(&self, value: &str) -> String {
        format!("\"{}\"", revision(&links::id_of(&self.link.token), value))
    }
}

/// What the page shows of a link, as JSON: who sent it, what it allows, and
/// each file with where it stands. It names no computer, no address and
/// nothing secret.
pub(crate) async fn data(c: &Catalog, r: &Resolved) -> Value {
    let version = |(p, f): &(Part, Found)| r.stack(p, f).map_or(1, |(v, _)| v);
    let newest = r.files.iter().map(version).max().unwrap_or(1);
    let mut files: Vec<&(Part, Found)> = r.files.iter().filter(|(_, f)| !f.dir).collect();
    files.sort_by_cached_key(|x| (r.folder(&x.0, &x.1), Reverse(version(x)), x.1.path.clone()));
    let mut noted = HashSet::new();
    if r.link.comments || r.link.approve {
        let spaces: HashSet<_> = files.iter().map(|(p, _)| r.space_of(p)).collect();
        for space in spaces {
            noted.extend(notes::comment_docs(c, space).await);
        }
    }
    let rows: Vec<_> = files
        .into_iter()
        .map(|(p, f)| row(c, r, p, f, newest, &noted))
        .collect();
    let files: Vec<Value> = futures::stream::iter(rows)
        .buffered(AT_ONCE)
        .collect()
        .await;
    let l = &r.link;
    let left = (l.limit > 0).then(|| (l.limit - r.used).max(0));
    json!({
        "title": r.title,
        "by": l.by,
        "to": l.to,
        "note": l.note,
        "created": l.created,
        "expires": l.expires,
        "left": left,
        "download": l.download,
        "comments": l.comments,
        "approve": l.approve,
        "files": files,
    })
}

/// One file of [`data`]; `newest`: the latest version there is of what was
/// sent.
async fn row(
    c: &Catalog,
    r: &Resolved,
    part: &Part,
    f: &Found,
    newest: usize,
    noted: &HashSet<String>,
) -> Value {
    let stack = r.stack(part, f);
    let (v, versions) = stack.unwrap_or((1, 1));
    let ok = r.reachable(c, part, f).await;
    let said = if !noted.is_empty() && noted.contains(&notes::doc_of(r, part, f)) {
        notes::summary(c, r, part, f).await
    } else {
        notes::Summary::default()
    };
    json!({
        "part": part.id,
        "path": f.path,
        "name": f.name,
        "folder": r.folder(part, f),
        "size": f.size,
        "mtime": f.mtime,
        "media": media_of(&f.name),
        "ok": ok,
        "version": revision(&links::id_of(&r.link.token), &r.version(part, f)),
        "stack": if stack.is_some() { "sent" } else { "" },
        "v": v,
        "versions": versions,
        "latest": stack.is_none() || v == newest,
        "notes": said.notes,
        "open": said.open,
        "review": said.review,
    })
}

/// `GET /s/{space}/{token}`: the link's page. Opening it is written down for
/// its sender, once a visit, unless a program is asking (a chat's preview).
pub async fn page(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    OriginalUri(uri): OriginalUri,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let base = gate::base(&uri, "");
    let r = match enter(&c, &space_id, &token, &headers).await {
        Ok(r) => r,
        Err(s) => return gate::shut_page(&s, &base),
    };
    let guest = Guest::of(&headers);
    if method == Method::GET && visits::person(&headers) {
        visits::note(&c, &space_id, &token, &guest, What::Open, "", "", true).await;
    }
    let html = page::render(&data(&c, &r).await, &base);
    let mut res = page::answer(StatusCode::OK, html);
    guest.keep(&headers, &mut res);
    res
}

/// `GET /s/{space}/{token}/data`: [`data`], for the page as it stays open.
pub async fn poll(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    headers: HeaderMap,
) -> Response {
    match enter(&c, &space_id, &token, &headers).await {
        Ok(r) => gate::quiet(axum::Json(data(&c, &r).await).into_response()),
        Err(s) => s.into_response(),
    }
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub struct Unlock {
    password: String,
}

/// `POST /s/{space}/{token}/unlock`: a link's password, from its page's
/// form. The right one leads back to the page with a cookie that opens it.
pub async fn unlock(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    Form(said): Form<Unlock>,
) -> Response {
    let base = gate::base(&uri, "/unlock");
    let standing = match link_of(&c.rooms, &space_id, &token).await {
        Some((l, used)) => gate::standing(&l, used, drive_files::now_ms()).map(|()| l),
        None => Err(Shut::Missing),
    };
    let link = match standing {
        Ok(l) => l,
        Err(s) => return gate::shut_page(&s, &base),
    };
    match gate::unlock(&space_id, &link, said.password).await {
        Ok(()) => {
            let mut res = gate::quiet(Redirect::to(&base).into_response());
            gate::remember(&link, &base, &headers, &mut res);
            res
        }
        Err(s) => {
            tracing::info!(share.space = %space_id, share.shut = ?s.status(), "a link's password was not taken");
            gate::shut_page(&s, &base)
        }
    }
}

/// `GET /s/{space}/{token}/grant`: what the link gives, for an app opened
/// by it (docs/web.md): its level (view, comment, edit), the person whose
/// parts it shows (empty: everyone's), its expiry, and its files, each
/// read through `/s/{space}/{token}/file?part=&path=`. A file's `path` is
/// its path in its location, or for a Drive-tree part its path in the tree
/// from the top (`Studio/Setlists/sunday.setlist`), as `/tree/file` names it.
pub async fn grant(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    headers: HeaderMap,
) -> Response {
    let r = match enter(&c, &space_id, &token, &headers).await {
        Ok(r) => r,
        Err(s) => return s.into_response(),
    };
    let files: Vec<Value> = r
        .files
        .iter()
        .filter(|(_, f)| !f.dir)
        .map(|(part, f)| {
            json!({
                "part": part.id,
                "label": part.label,
                "path": f.path,
                "name": f.name,
                "size": f.size,
                "mtime": f.mtime,
            })
        })
        .collect();
    let l = &r.link;
    let (id, name) = match &r.project {
        Some(p) => (p.id.as_str(), p.name.as_str()),
        None => ("", r.title.as_str()),
    };
    let mut res = axum::Json(json!({
        "space": r.space,
        "project": { "id": id, "name": name },
        "level": l.level(),
        "person": l.person,
        "kinds": l.kinds,
        "download": l.download,
        "comments": l.comments,
        "expires": l.expires,
        // As `/orgs` says it: this node lets the holder meet the others here.
        "meets": meets(l),
        "files": files,
    }))
    .into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// Whether a link is for working on a project's songs with the others, over
/// `/sync`: one of a whole project, that opens without a password.
pub(crate) fn meets(l: &Link) -> bool {
    l.scope == Scope::Project && l.kinds.is_empty() && !l.locked() && l.limit == 0
}

/// Text as one part of a URL.
fn enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
