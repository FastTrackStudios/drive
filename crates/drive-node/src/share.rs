//! Share links: `/s/{space}/{token}` shows a project's files (or only some
//! kinds of them, "all the audio") to anyone holding the link, and lets
//! them download one file or everything as one zip.
//!
//! Where a file comes from, fastest first:
//! 1. kept available and in a public storage (the R2 bucket): a redirect
//!    there;
//! 2. kept available on the node: from the node;
//! 3. a storage server that has a copy and is on (Starcommand);
//! 4. the computer that holds the part, if it is on;
//! 5. any other computer with a copy that is on.
//!
//! What is not kept available travels from the computer that has it, through
//! the node, when it is asked for. A link that keeps its files on the server
//! ([`Share::keep`]) has them kept available while it works, by the
//! computers that have them.
//!
//! A file still being hashed there when it is first asked for: [`ready()`].
//! What of a project is on one computer only: [`only_on()`].
//!
//! A part of the org's Drive tree (`location == TREE`: a folder, or one
//! file) offers the tree's files under its path, by their tree paths
//! (`Studio/Songs/Know Me/chart.kf`); their bytes are the node's blobs,
//! by each file's tree hash.

use std::collections::HashMap;

use axum::body::{Body, Bytes};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use drive_files::placement::Role;
use drive_files::projects::{self, Available, Part, Project, Share};
use drive_files::{space, tree};
use drive_spine::comments::{self, Anchor, Target};
use drive_spine::kinds::Kinds;

use futures::StreamExt;

use crate::catalog::Catalog;
use crate::store::Found;
use crate::zipstream;

mod only_on;
mod ready;

pub use only_on::only_on;
use ready::READY_JS;
pub use ready::{Preparing, ready};

/// A share, resolved: its project, and every file it offers.
struct Resolved {
    share: Share,
    project: Project,
    /// The project's org.
    space: String,
    files: Vec<(Part, Found)>,
    /// The Drive-tree files among `files`, by (org, tree path).
    tree: HashMap<(String, String), TreeFile>,
    /// Each org whose locations hold parts (the project's own, and those
    /// that lend it folders): what the share needs to know of it.
    spaces: HashMap<String, SpaceView>,
}

/// What serving a Drive-tree file needs: its bytes' hash (a blob of the
/// node's) and its tree id (where its comments are).
struct TreeFile {
    hash: String,
    id: String,
}

/// A tree part's files: what the share lists, and how to serve each. A
/// file with no bytes yet (or a page, whose text is not a blob) is left
/// out.
async fn tree_part(c: &Catalog, space_id: &str, part: &Part) -> Vec<(Found, TreeFile)> {
    c.rooms
        .peek(&drive_files::files_doc(space_id), |d| {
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

/// One org's side of a share.
#[derive(Default)]
struct SpaceView {
    /// location id → (its device, its name, its device's name).
    locations: HashMap<String, (String, String, String)>,
    /// location id → path → its record, for files kept available.
    available: HashMap<String, HashMap<String, Available>>,
    /// storage id → public URL.
    public: HashMap<String, String>,
    /// Devices whose agent is connected.
    online: Vec<String>,
    /// Storage-server devices.
    servers: Vec<String>,
    /// blob hash → its holders, for files kept available.
    holders: HashMap<String, Vec<String>>,
}

async fn view(c: &Catalog, space_id: &str) -> SpaceView {
    let (locations, devices, public, available, holders) = c
        .rooms
        .read(&drive_files::space_doc(space_id), |d| {
            let locations = space::locations(d);
            let available: HashMap<String, HashMap<String, Available>> = locations
                .iter()
                .map(|l| (l.id.clone(), projects::available(d, &l.id)))
                .collect();
            let holders: HashMap<String, Vec<String>> = available
                .values()
                .flat_map(|m| m.values())
                .map(|a| {
                    (
                        a.hash.clone(),
                        space::holders(d, &a.hash)
                            .into_iter()
                            .map(|(w, _)| w)
                            .collect(),
                    )
                })
                .collect();
            (
                locations,
                space::devices(d),
                space::public(d),
                available,
                holders,
            )
        })
        .await;
    let names: HashMap<&str, &str> = devices
        .iter()
        .map(|d| (d.id.as_str(), d.name.as_str()))
        .collect();
    SpaceView {
        locations: locations
            .iter()
            .map(|l| {
                (
                    l.id.clone(),
                    (
                        l.device.clone(),
                        l.name.clone(),
                        names.get(l.device.as_str()).unwrap_or(&"").to_string(),
                    ),
                )
            })
            .collect(),
        available,
        public,
        online: c.rooms.agents_online(space_id).await,
        servers: devices
            .iter()
            .filter(|d| Role::of(&d.roles) == Role::StorageServer)
            .map(|d| d.id.clone())
            .collect(),
        holders,
    }
}

async fn resolve(c: &Catalog, space_id: &str, token: &str) -> Result<Resolved, StatusCode> {
    let doc = drive_files::space_doc(space_id);
    let (share, all) = c
        .rooms
        .peek(&doc, |d| (projects::share(d, token), projects::projects(d)))
        .await;
    let Some(share) = share else {
        tracing::warn!(share.space = %space_id, "a share link that does not exist was asked for");
        return Err(StatusCode::NOT_FOUND);
    };
    // Past its expiry a link is gone, the same 404 as one that never was.
    if share.expired(drive_files::now_ms()) {
        tracing::info!(share.space = %space_id, "an expired share link was asked for");
        return Err(StatusCode::NOT_FOUND);
    }
    let project = all
        .into_iter()
        .find(|p| p.id == share.project)
        .ok_or(StatusCode::NOT_FOUND)?;
    offered(c, space_id, share, project).await
}

/// What a share of `project` offers now.
async fn offered(
    c: &Catalog,
    space_id: &str,
    share: Share,
    mut project: Project,
) -> Result<Resolved, StatusCode> {
    // A part in another org's location only when that org lends it to
    // this project (drive#52): otherwise it is not this link's to give.
    let mut lent = HashMap::new();
    let mut kept_parts = Vec::new();
    for part in std::mem::take(&mut project.parts) {
        let theirs = part.space_in(space_id).to_string();
        if theirs != space_id {
            if !lent.contains_key(&theirs) {
                let l = c
                    .rooms
                    .peek(&drive_files::space_doc(&theirs), projects::lends)
                    .await;
                lent.insert(theirs.clone(), l);
            }
            let ok = lent[&theirs]
                .iter()
                .any(|l| l.org == space_id && l.matches(&theirs, &project, &part));
            if !ok {
                continue;
            }
        }
        kept_parts.push(part);
    }
    project.parts = kept_parts;
    let kinds = c
        .rooms
        .peek(&drive_spine::spine_doc(space_id), Kinds::load)
        .await;
    let allowed = kinds.families(&share.kinds);
    // A file inside two parts (Mixes inside the song's folder) is listed
    // once, under the most specific part.
    let mut parts: Vec<&Part> = project.parts.iter().collect();
    parts.sort_by_key(|p| std::cmp::Reverse(p.path.len()));
    let mut seen = std::collections::HashSet::new();
    let mut files = Vec::new();
    let mut tree_files = HashMap::new();
    let mut spaces = HashMap::new();
    for part in parts {
        let theirs = part.space_in(space_id);
        if !spaces.contains_key(theirs) {
            spaces.insert(theirs.to_string(), view(c, theirs).await);
        }
        let found: Vec<(Found, Option<TreeFile>)> = if part.in_tree() {
            tree_part(c, theirs, part)
                .await
                .into_iter()
                .map(|(f, t)| (f, Some(t)))
                .collect()
        } else {
            c.rooms
                .store
                .under(theirs, &part.location, &part.path)
                .await
                .map_err(|e| {
                    tracing::warn!(error = %e, "a share's files could not be listed");
                    StatusCode::INTERNAL_SERVER_ERROR
                })?
                .into_iter()
                .map(|f| (f, None))
                .collect()
        };
        for (f, t) in found {
            if (allowed.is_empty() || allowed.contains(&kinds.of_file(&f.name, false).id))
                && seen.insert((theirs.to_string(), f.location.clone(), f.path.clone()))
            {
                if let Some(t) = t {
                    tree_files.insert((theirs.to_string(), f.path.clone()), t);
                }
                files.push((part.clone(), f));
            }
        }
    }
    Ok(Resolved {
        share,
        project,
        space: space_id.to_string(),
        files,
        tree: tree_files,
        spaces,
    })
}

impl Resolved {
    /// The org whose location a part is in.
    fn space_of<'a>(&'a self, part: &'a Part) -> &'a str {
        part.space_in(&self.space)
    }

    /// A Drive-tree file of the share; `None` for a location's.
    fn tree_file(&self, part: &Part, f: &Found) -> Option<&TreeFile> {
        if !part.in_tree() {
            return None;
        }
        self.tree
            .get(&(self.space_of(part).to_string(), f.path.clone()))
    }

    /// Where a file's comments are: a tree file's by its tree id (as the
    /// Drive app keeps them), a location's by its path.
    fn target(&self, part: &Part, f: &Found) -> Target {
        match self.tree_file(part, f) {
            Some(t) => Target::File(t.id.clone()),
            None => Target::Indexed {
                location: part.location.clone(),
                path: f.path.clone(),
            },
        }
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

    /// Where a kept-available file is in a public storage, if it is.
    fn public_url(&self, part: &Part, a: &Available) -> Option<String> {
        let v = self.view(part)?;
        let held = v.holders.get(&a.hash)?;
        v.public
            .iter()
            .find(|(sid, _)| held.contains(sid))
            .map(|(_, url)| format!("{url}/{}", drive_files::blob::key(&a.hash)))
    }

    fn on(&self, part: &Part, location: &str) -> bool {
        self.view(part).is_some_and(|v| {
            v.locations
                .get(location)
                .is_some_and(|(dev, _, _)| v.online.contains(dev))
        })
    }

    /// Whether a file can be had now: kept available, or some computer
    /// with a copy (its own, a storage server's mirror, …) is on.
    async fn reachable(&self, c: &Catalog, part: &Part, f: &Found) -> bool {
        if part.in_tree() {
            return match self.tree_file(part, f) {
                Some(t) => c.blobs.has(&t.hash).await.unwrap_or(false),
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

    fn find(&self, part_id: &str, path: &str) -> Option<&(Part, Found)> {
        self.files
            .iter()
            .find(|(p, f)| p.id == part_id && f.path == path)
    }
}

/// Bring a file's bytes to the node from the best online source; its hash.
async fn bring(c: &Catalog, r: &Resolved, part: &Part, f: &Found) -> Result<Got, &'static str> {
    if part.in_tree() {
        return match r.tree_file(part, f) {
            Some(t) if c.blobs.has(&t.hash).await.unwrap_or(false) => Ok(Got::Blob(t.hash.clone())),
            _ => Err("this file's bytes are not on the server"),
        };
    }
    if let Some(a) = r.kept(part, f)
        && c.blobs.has(&a.hash).await.unwrap_or(false)
    {
        return Ok(Got::Blob(a.hash.clone()));
    }
    let space_id = r.space_of(part);
    let Some(v) = r.view(part) else {
        return Err("every computer that has this file is off");
    };
    // Every location holding the same content, storage servers first, then
    // the part's own, then the rest; only those whose device is on.
    let mut sources: Vec<(u8, String, String)> = Vec::new();
    if !f.sampled.is_empty() {
        for copy in c
            .rooms
            .store
            .copies(space_id, &f.sampled, f.size)
            .await
            .unwrap_or_default()
        {
            let Some((dev, _, _)) = v.locations.get(&copy.location) else {
                continue;
            };
            if !v.online.contains(dev) {
                continue;
            }
            let rank = if v.servers.contains(dev) {
                0
            } else if copy.location == part.location {
                1
            } else {
                2
            };
            sources.push((rank, copy.location, copy.path));
        }
    }
    if sources.is_empty()
        && v.locations
            .get(&part.location)
            .is_some_and(|(d, _, _)| v.online.contains(d))
    {
        sources.push((1, part.location.clone(), f.path.clone()));
    }
    sources.sort();
    for (_, loc, path) in sources {
        // Over iroh when that computer serves files that way: streamed,
        // not uploaded whole first (docs/transfer.md).
        if let Some((dev, _, _)) = v.locations.get(&loc) {
            let ask = drive_proto::Browse::ProvideLocation {
                location: loc.clone(),
                path: path.clone(),
            };
            match crate::transfer::provide(&c.rooms, space_id, dev, ask).await {
                Ok(Some((got, src))) => {
                    if c.blobs.has(&got.hash).await.unwrap_or(false) {
                        return Ok(Got::Blob(got.hash));
                    }
                    return Ok(Got::Device(got, src));
                }
                Ok(None) => {}
                Err(_) => continue,
            }
        }
        if let Ok(h) = c.rooms.fetch(space_id, &loc, &path).await {
            return Ok(Got::Blob(h));
        }
    }
    Err("every computer that has this file is off")
}

/// Where a shared file's bytes are now.
enum Got {
    /// On the node, as a blob.
    Blob(String),
    /// On a computer that serves it over iroh.
    Device(drive_proto::Provided, drive_transfer::Source),
}

/// `/s/{space}/{token}`: the share's page.
pub async fn page(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
) -> Response {
    let r = match resolve(&c, &space_id, &token).await {
        Ok(r) => r,
        Err(s) => {
            return (
                s,
                Html(shell(
                    "Not found",
                    "<p class=empty>This link does not exist, or was taken back.</p>",
                )),
            )
                .into_response();
        }
    };
    let base = format!("/s/{}/{}", enc(&space_id), enc(&token));
    let total: i64 = r.files.iter().map(|(_, f)| f.size).sum();
    let mut ok_files = std::collections::HashSet::new();
    for (p, f) in &r.files {
        if r.reachable(&c, p, f).await {
            ok_files.insert((p.id.clone(), f.path.clone()));
        }
    }
    let reach = ok_files.len();
    let what = if r.share.kinds.is_empty() {
        "files".to_string()
    } else {
        format!("{} files", r.share.kinds.join(", "))
    };
    let mut body = format!(
        "<header><h1>{}</h1><p>{} {} · {}</p>{}</header>",
        esc(&r.project.name),
        r.files.len(),
        esc(&what),
        human(total.max(0) as u64),
        if r.share.download {
            format!("<a class=all href=\"{base}/zip\">Download all</a>")
        } else {
            String::new()
        }
    );
    if reach < r.files.len() {
        let detail = if r.share.download {
            "the zip leaves them out (and says which)."
        } else {
            "they will play once it is back on."
        };
        body.push_str(&format!(
            "<p class=note>{} of them are on a computer that is off right now; {detail}</p>",
            r.files.len() - reach
        ));
    }
    for part in &r.project.parts {
        let mine: Vec<&(Part, Found)> = r.files.iter().filter(|(p, _)| p.id == part.id).collect();
        if mine.is_empty() {
            continue;
        }
        let from = r
            .view(part)
            .and_then(|v| v.locations.get(&part.location))
            .map_or(String::new(), |(_, _, dev)| dev.clone());
        body.push_str(&format!(
            "<h2>{} <span>{}</span></h2><ul>",
            esc(&part.label),
            esc(&from)
        ));
        for (p, f) in mine {
            let ok = ok_files.contains(&(p.id.clone(), f.path.clone()));
            let href = format!("{base}/file?part={}&path={}", enc(&p.id), enc(&f.path));
            let play_href = if r.share.download {
                href.clone()
            } else {
                format!("{href}&inline=1")
            };
            let fast = r.kept(p, f).is_some();
            // From a computer: its download may have to wait for it.
            let waits = ok && !fast && !p.in_tree();
            // Review: a player for audio and video (when reachable), and the
            // file's comments (when enabled on the link, even if the host
            // computer is currently off).
            let media = media_of(&f.name);
            let nodl = if r.share.download {
                ""
            } else {
                " controlsList=\"nodownload\""
            };
            let player = if ok {
                match media {
                    Some("audio") => {
                        format!("<audio controls{nodl} preload=none src=\"{play_href}\"></audio>")
                    }
                    Some(_) => {
                        format!("<video controls{nodl} preload=none src=\"{play_href}\"></video>")
                    }
                    None => String::new(),
                }
            } else {
                String::new()
            };
            let review = if r.share.comments {
                let at = if ok && media.is_some() {
                    "<label class=atl><input type=checkbox name=at checked> at <span class=now>0:00</span></label>"
                } else {
                    ""
                };
                format!(
                    "<div class=review data-part=\"{}\" data-path=\"{}\">{player}<div class=cm></div>\
                     <form><input name=name placeholder=\"Your name\" required maxlength=80>\
                     <textarea name=body required maxlength=4000 placeholder=\"Leave a note\"></textarea>\
                     <div class=row>{at}<button>Comment</button></div></form></div>",
                    esc(&p.id),
                    esc(&f.path)
                )
            } else if !player.is_empty() {
                format!("<div class=review>{player}</div>")
            } else {
                String::new()
            };
            let label = if ok && r.share.download {
                let ready = if waits {
                    format!(
                        " data-ready=\"{base}/ready?part={}&path={}\"",
                        enc(&p.id),
                        enc(&f.path)
                    )
                } else {
                    String::new()
                };
                format!("<a href=\"{href}\"{ready}>{}</a>", esc(p.relative(&f.path)))
            } else {
                esc(p.relative(&f.path))
            };
            body.push_str(&format!(
                "<li class=\"{}\"><div class=line>{label}<span class=size>{}</span>{}</div>{review}</li>",
                if ok { "" } else { "off" },
                human(f.size.max(0) as u64),
                if fast {
                    "<span class=tag>ready</span>"
                } else if waits {
                    "<span class=\"tag state\" role=status hidden></span>"
                } else if ok {
                    ""
                } else {
                    "<span class=tag>computer off</span>"
                }
            ));
        }
        body.push_str("</ul>");
    }
    if r.share.comments {
        body.push_str(&format!("<script>{REVIEW_JS}</script>"));
    }
    if reach > 0 {
        body.push_str(&format!("<script>{READY_JS}</script>"));
    }
    Html(shell(&r.project.name, &body)).into_response()
}

/// Audio or video, by extension: the share page plays these.
fn media_of(name: &str) -> Option<&'static str> {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "wav" | "mp3" | "flac" | "aif" | "aiff" | "m4a" | "ogg" | "opus" => Some("audio"),
        "mp4" | "mov" | "m4v" | "webm" => Some("video"),
        _ => None,
    }
}

fn link_id(token: &str) -> String {
    let mut h = blake3::Hasher::new_derive_key("drive link id v1");
    h.update(token.as_bytes());
    h.finalize().to_hex()[..16].to_string()
}

fn guest_name(raw: &str) -> &str {
    let mut name = raw.trim();
    loop {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with("(guest)") {
            name = name[..name.len() - "(guest)".len()].trim_end();
        } else {
            break;
        }
    }
    name
}

/// `/s/{space}/{token}/comments?part=&path=`: a shared file's comments.
pub async fn comments(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let r = match resolve(&c, &space_id, &token).await {
        Ok(r) => r,
        Err(s) => return s.into_response(),
    };
    if !r.share.comments {
        return (StatusCode::FORBIDDEN, "comments are off on this link").into_response();
    }
    let Some((part, f)) = r.find(
        q.get("part").map_or("", String::as_str),
        q.get("path").map_or("", String::as_str),
    ) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let id = drive_proto::qualify(r.space_of(part), &r.target(part, f).doc_id());
    let threads = c.rooms.peek(&id, comments::threads).await;
    let link = link_id(&token);
    let json: Vec<serde_json::Value> = threads
        .into_iter()
        .filter(|t| !t.root.deleted && (t.root.link == link || t.root.shown))
        .map(|t| {
            serde_json::json!({
                "id": t.root.id,
                "by": t.root.by,
                "created": t.root.created,
                "body": t.root.body,
                "resolved": t.root.resolved,
                "version": t.root.version,
                "at": match t.root.anchor { Anchor::Time { start_ms, .. } => Some(start_ms), _ => None },
                "replies": t.replies.iter().filter(|x| !x.deleted).map(|x| serde_json::json!({ "by": x.by, "body": x.body, "created": x.created })).collect::<Vec<_>>(),
            })
        })
        .collect();
    axum::Json(serde_json::json!({ "threads": json, "version": f.sampled })).into_response()
}

#[derive(serde::Deserialize)]
pub struct GuestComment {
    part: String,
    path: String,
    name: String,
    body: String,
    at_ms: Option<i64>,
}

/// `POST /s/{space}/{token}/comments`: a guest's note on a shared file (the
/// link is the permission; the guest names themself).
pub async fn comment(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    axum::Json(g): axum::Json<GuestComment>,
) -> Response {
    let (name, text) = (guest_name(&g.name), g.body.trim());
    if name.is_empty()
        || text.is_empty()
        || name.chars().count() > 80
        || text.chars().count() > 4000
    {
        return (
            StatusCode::BAD_REQUEST,
            "a name and a note, please (up to 80 and 4000 characters)",
        )
            .into_response();
    }
    let r = match resolve(&c, &space_id, &token).await {
        Ok(r) => r,
        Err(s) => return s.into_response(),
    };
    if !r.share.comments {
        return (StatusCode::FORBIDDEN, "comments are off on this link").into_response();
    }
    let Some((part, f)) = r.find(&g.part, &g.path) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let id = drive_proto::qualify(r.space_of(part), &r.target(part, f).doc_id());
    let by = format!("{name} (guest)");
    let author = format!("guest:{name}");
    let anchor = match g.at_ms {
        Some(ms) if ms >= 0 => Anchor::Time {
            start_ms: ms,
            end_ms: ms,
        },
        _ => Anchor::Whole,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let added = c
        .rooms
        .edit(&id, &by, |d| {
            comments::add_from(
                d,
                comments::New {
                    author: &author,
                    by: &by,
                    body: text,
                    anchor,
                    version: &f.sampled,
                    parent: None,
                },
                &link_id(&token),
                now,
            )
            .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())
        .flatten();
    match added {
        Ok(cid) => {
            tracing::info!(share.space = %space_id, comment.id = %cid, "a guest commented on a shared file");
            axum::Json(serde_json::json!({ "id": cid })).into_response()
        }
        Err(e) => {
            tracing::warn!(error = %e, "a guest comment did not save");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// The share page's review script: plays a file, lists its comments
/// (a time jumps the player there), and posts a guest's note at the
/// current time.
const REVIEW_JS: &str = r#"
const B=location.pathname.replace(/\/$/,'');
const fmt=ms=>{const s=Math.floor(ms/1000);return Math.floor(s/60)+':'+String(s%60).padStart(2,'0')};
const esc=t=>String(t).replace(/[&<>"]/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));
document.querySelectorAll('.review[data-part]').forEach(r=>{
  const part=r.dataset.part,path=r.dataset.path,au=r.querySelector('audio,video'),list=r.querySelector('.cm'),f=r.querySelector('form');
  const q='part='+encodeURIComponent(part)+'&path='+encodeURIComponent(path);
  const load=async()=>{
    const j=await(await fetch(B+'/comments?'+q)).json();
    list.innerHTML=j.threads.map(t=>'<div class=c>'+(t.at!=null?'<button type=button class=at data-ms='+t.at+'>'+fmt(t.at)+'</button>':'')
      +'<b>'+esc(t.by)+'</b> <span class=when>'+new Date(t.created).toLocaleString()+'</span>'
      +(t.resolved?' <span class=tag>resolved</span>':'')+(t.version!==j.version?' <span class=tag>earlier version</span>':'')
      +'<p>'+esc(t.body)+'</p>'+t.replies.map(x=>'<div class=reply><b>'+esc(x.by)+'</b> '+esc(x.body)+'</div>').join('')+'</div>').join('');
    list.querySelectorAll('.at').forEach(b=>b.onclick=()=>{if(au){au.currentTime=b.dataset.ms/1000;au.play()}});
  };
  f.name.value=localStorage.getItem('drive:guest')||'';
  if(au)au.addEventListener('timeupdate',()=>{const l=f.querySelector('.now');if(l)l.textContent=fmt(au.currentTime*1000)});
  f.onsubmit=async e=>{
    e.preventDefault();localStorage.setItem('drive:guest',f.name.value);
    const body={part,path,name:f.name.value,body:f.body.value};
    if(au&&f.at&&f.at.checked)body.at_ms=Math.round(au.currentTime*1000);
    const res=await fetch(B+'/comments',{method:'POST',headers:{'content-type':'application/json'},body:JSON.stringify(body)});
    if(res.ok){f.body.value='';load()}else alert(await res.text());
  };
  load();
});
"#;

fn safe_redirect(url: &str) -> bool {
    url.starts_with("https://") || url.starts_with("http://")
}

fn safe_zip_piece(s: &str) -> String {
    let cleaned = s.replace(['/', '\\', '\0'], "_");
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() {
        "_".into()
    } else {
        trimmed.into()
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
) -> Response {
    let r = match resolve(&c, &space_id, &token).await {
        Ok(r) => r,
        Err(s) => return s.into_response(),
    };
    let files: Vec<serde_json::Value> = r
        .files
        .iter()
        .filter(|(_, f)| !f.dir)
        .map(|(part, f)| {
            serde_json::json!({
                "part": part.id,
                "label": part.label,
                "path": f.path,
                "name": f.name,
                "size": f.size,
                "mtime": f.mtime,
            })
        })
        .collect();
    let mut res = axum::Json(serde_json::json!({
        "space": r.space,
        "project": { "id": r.project.id, "name": r.project.name },
        "level": r.share.level,
        "person": r.share.person,
        "kinds": r.share.kinds,
        "download": r.share.download,
        "comments": r.share.comments,
        "expires": r.share.expires,
        // As `/orgs` says it: this node lets the holder meet the others here.
        "meets": r.share.kinds.is_empty(),
        "files": files,
    }))
    .into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// `/s/{space}/{token}/file?part=&path=`: one file of the share.
pub async fn file(
    UrlPath((space_id, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    Query(q): Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
) -> Response {
    let r = match resolve(&c, &space_id, &token).await {
        Ok(r) => r,
        Err(s) => return s.into_response(),
    };
    let (part_id, path) = (
        q.get("part").map_or("", String::as_str),
        q.get("path").map_or("", String::as_str),
    );
    let Some((part, f)) = r.find(part_id, path) else {
        tracing::warn!(share.space = %space_id, "a file outside a share was asked for");
        return StatusCode::NOT_FOUND.into_response();
    };
    let inline = crate::wants_inline(&q) || !r.share.download;
    if !r.share.download && !(crate::wants_inline(&q) && media_of(&f.name).is_some()) {
        return (StatusCode::FORBIDDEN, "downloads are off on this link").into_response();
    }
    if r.share.download
        && let Some(url) = r.kept(part, f).and_then(|a| r.public_url(part, a))
        && safe_redirect(&url)
    {
        return Redirect::temporary(&url).into_response();
    }
    match bring(&c, &r, part, f).await {
        Ok(Got::Blob(hash)) => {
            let mut query = HashMap::new();
            query.insert("name".to_string(), f.name.clone());
            if inline {
                query.insert("inline".to_string(), "1".to_string());
            }
            match crate::get_blob_ranged(
                UrlPath(hash),
                Query(query),
                headers,
                State(c.blobs.clone()),
            )
            .await
            {
                Ok(resp) => resp,
                Err(s) => s.into_response(),
            }
        }
        Ok(Got::Device(got, src)) => match c.rooms.transfer.get() {
            Some(t) => {
                let reply = crate::transfer::Reply {
                    name: f.name.clone(),
                    cache: Some(c.blobs.clone()),
                    inline,
                };
                crate::transfer::respond(t, &got, src, &headers, reply)
            }
            None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
        Err(why) => (StatusCode::SERVICE_UNAVAILABLE, why).into_response(),
    }
}

// Only a full content hash identifies the bytes. An online device's
// sampled index entry alone cannot safely validate a resumed archive.
fn archive_tag(entries: &[zipstream::Entry], hashes: &[String]) -> String {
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

async fn resume(store: &crate::store::Store, hashes: &[String], count: usize) -> Option<Vec<u32>> {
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

/// `/s/{space}/{token}/zip`: everything reachable, as one zip (stored, not
/// compressed: audio does not shrink), streamed as each file arrives.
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
    headers: axum::http::HeaderMap,
) -> Response {
    let mut r = match resolve(&c, &space_id, &token).await {
        Ok(r) => r,
        Err(s) => return s.into_response(),
    };
    if !r.share.download {
        return (StatusCode::FORBIDDEN, "downloads are off on this link").into_response();
    }
    let name = format!(
        "{}.zip",
        r.project.name.replace(['/', '\\', '"', '\r', '\n'], "_")
    );
    let mut entries = Vec::new();
    // Discovery order isn't part of the archive. Stabilize both the ZIP
    // entries and MISSING.txt across independent requests.
    r.files
        .sort_by(|(a, f), (b, g)| (&a.label, &f.path, &a.id).cmp(&(&b.label, &g.path, &b.id)));
    // Index in `r.files` of each entry; `None`: MISSING.txt.
    let mut sources = Vec::new();
    let mut missing = Vec::new();
    for (i, (part, f)) in r.files.iter().enumerate() {
        let rel: Vec<String> = part
            .relative(&f.path)
            .split('/')
            .filter(|p| !p.is_empty() && *p != "." && *p != "..")
            .map(safe_zip_piece)
            .collect();
        let entry = format!("{}/{}", safe_zip_piece(&part.label), rel.join("/"));
        if r.reachable(&c, part, f).await {
            entries.push(zipstream::Entry {
                name: entry,
                size: u64::try_from(f.size).unwrap_or(0),
            });
            sources.push(Some(i));
        } else {
            missing.push(entry);
        }
    }
    let note = (!missing.is_empty()).then(|| {
        Bytes::from(format!(
            "These files are on a computer that was off when this zip was made. Download again later for them.\n\n{}\n",
            missing.join("\n")
        ))
    });
    if let Some(note) = &note {
        entries.push(zipstream::Entry {
            name: "MISSING.txt".into(),
            size: note.len() as u64,
        });
        sources.push(None);
    }
    let len = zipstream::len(&entries);
    // A kept record can outlive the local blob. In that case bring() may
    // fall back to a device whose bytes we cannot identify in advance.
    let mut known = Vec::with_capacity(entries.len());
    for source in &sources {
        let hash = match source {
            Some(i) => {
                let (part, f) = &r.files[*i];
                if part.in_tree() {
                    r.tree_file(part, f).map(|t| t.hash.clone())
                } else if let Some(a) = r.kept(part, f)
                    && c.blobs.has(&a.hash).await.unwrap_or(false)
                {
                    Some(a.hash.clone())
                } else {
                    None
                }
            }
            None => note.as_ref().map(|b| drive_files::hash::of_bytes(b)),
        };
        let Some(hash) = hash else { break };
        known.push(hash);
    }
    let hashes = (known.len() == entries.len()).then_some(known);
    let tag = hashes.as_ref().map(|hashes| archive_tag(&entries, hashes));
    let mut window = zipstream::Window::full(len);
    let mut partial = None;
    if let (Some(tag), Some(hashes)) = (&tag, &hashes)
        && let Some(range) = crate::requested_range(&headers, tag)
    {
        let Some((start, end)) = crate::byte_range(range, len) else {
            let mut resp = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
            resp.headers_mut().insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{len}")).unwrap(),
            );
            return crate::with_validator(resp, tag);
        };
        let skipped = zipstream::completed_before(&entries, start);
        let files = skipped.min(entries.len() - usize::from(note.is_some()));
        if let Some(mut crcs) = resume(&c.rooms.store, hashes, files).await {
            if skipped > files
                && let Some(bytes) = &note
            {
                crcs.push(crc32fast::hash(bytes));
            }
            window = zipstream::Window {
                start,
                end: end + 1,
                crcs,
            };
            partial = Some((start, end));
        }
    }
    tracing::info!(
        share.space = %space_id,
        zip.files = entries.len(),
        zip.missing = missing.len(),
        zip.bytes = len,
        "a share's zip is sent"
    );

    let r = std::sync::Arc::new(r);
    let sizes: Vec<u64> = entries.iter().map(|e| e.size).collect();
    let body = zipstream::recording(entries, window, move |i| {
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
                        return Err(std::io::Error::other("zip source changed since planning"));
                    }
                    if size == 0 && hash != drive_files::hash::of_bytes(&[]) {
                        return Err(std::io::Error::other("empty file has the wrong hash"));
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

    let mut resp = Response::new(Body::from_stream(body));
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    if let Some((start, end)) = partial {
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start + 1));
        h.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")).unwrap(),
        );
    }
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    if partial.is_some() {
        *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
    }
    match tag {
        Some(tag) => crate::with_validator(resp, &tag),
        None => resp,
    }
}

type Pieces = futures::stream::BoxStream<'static, std::io::Result<Bytes>>;

/// A file of the zip as a stream of pieces, `size` bytes as its entry says;
/// an error when it cannot be had or is not that size now.
async fn open(
    c: &Catalog,
    r: &Resolved,
    part: &Part,
    f: &Found,
    size: u64,
) -> std::io::Result<(String, Pieces)> {
    let changed = |now: u64| {
        std::io::Error::other(format!(
            "{} is {now} bytes now, not the {size} the zip was sized for",
            f.path
        ))
    };
    match bring(c, r, part, f).await.map_err(std::io::Error::other)? {
        Got::Blob(hash) => {
            let now = c
                .blobs
                .size(&hash)
                .await
                .map_err(|e| std::io::Error::other(e.to_string()))?
                .ok_or_else(|| std::io::Error::other("the blob is gone"))?;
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
            let t = c
                .rooms
                .transfer
                .get()
                .ok_or_else(|| std::io::Error::other("transfers are not running"))?;
            Ok((
                got.hash,
                crate::transfer::tee(
                    t.clone(),
                    src.clone(),
                    c.blobs.clone(),
                    t.fetcher.stream(src, 0, size - 1),
                )
                .boxed(),
            ))
        }
    }
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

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

fn human(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KB", n as f64 / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1} MB", n as f64 / 1_048_576.0),
        _ => format!("{:.2} GB", n as f64 / 1_073_741_824.0),
    }
}

fn shell(title: &str, body: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=utf-8><meta name=viewport content=\"width=device-width, initial-scale=1\">\
         <title>{}</title><style>{CSS}</style></head><body><main>{body}<footer>Shared with Drive</footer></main></body></html>",
        esc(title)
    )
}

const CSS: &str = "\
:root{color-scheme:dark}*{box-sizing:border-box}\
body{margin:0;background:#000;color:#f4f4f5;font:15px/1.45 -apple-system,system-ui,sans-serif}\
main{max-width:760px;margin:0 auto;padding:28px 18px 60px}\
header{display:flex;flex-wrap:wrap;align-items:center;gap:6px 16px;margin-bottom:18px}\
h1{margin:0;font-size:28px;letter-spacing:-.02em;flex-basis:100%}\
header p{margin:0;color:#a1a1aa;flex:1}\
a.all{background:#f4f4f5;color:#000;text-decoration:none;font-weight:650;padding:10px 16px;border-radius:12px}\
.note{color:#f5d68a;font-size:14px}\
h2{font-size:13px;text-transform:uppercase;letter-spacing:.06em;color:#8b8b94;margin:24px 2px 8px}\
h2 span{text-transform:none;letter-spacing:0;font-weight:500;margin-left:6px}\
ul{list-style:none;margin:0;padding:0;background:#141417;border:1px solid #1d1d22;border-radius:14px}\
li{display:flex;align-items:center;gap:10px;padding:10px 14px;border-top:1px solid #1d1d22}\
li:first-child{border-top:0}\
li a{color:#2dd4bf;text-decoration:none;font-weight:600;flex:1;min-width:0;overflow-wrap:anywhere}\
li.off{color:#8b8b94}li.off{flex:1}\
.size{color:#8b8b94;font-size:13px;margin-left:auto;white-space:nowrap}\
.tag{font-size:11.5px;font-weight:650;padding:2px 8px;border-radius:9px;background:#1f1f23;color:#a1a1aa;white-space:nowrap}\
footer{margin-top:40px;color:#52525b;font-size:12px;text-align:center}\
li{flex-direction:column;align-items:stretch}.line{display:flex;align-items:center;gap:10px}\
.review{display:flex;flex-direction:column;gap:8px;margin-top:8px}\
.review audio,.review video{width:100%;max-height:320px;border-radius:10px}\
.cm .c{background:#1f1f23;border-radius:10px;padding:8px 10px;margin-bottom:6px}\
.cm .c p{margin:4px 0 0}.cm .when{color:#8b8b94;font-size:12px}\
.cm .reply{margin:6px 0 0 14px;font-size:14px;color:#d4d4d8}\
.at{background:#2dd4bf;color:#042f2a;border:0;border-radius:8px;padding:1px 7px;font-weight:700;margin-right:6px;cursor:pointer}\
form{display:flex;flex-direction:column;gap:6px}\
form input,form textarea{background:#0e0e11;color:#f4f4f5;border:1px solid #2b2b31;border-radius:10px;padding:8px 10px;font:inherit}\
form textarea{min-height:60px;resize:vertical}.row{display:flex;align-items:center;gap:10px}\
.row button{margin-left:auto;background:#f4f4f5;color:#000;border:0;border-radius:10px;padding:8px 14px;font-weight:650;cursor:pointer}\
.atl{color:#a1a1aa;font-size:13px}";
