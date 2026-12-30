//! The org's side of its links (`/links/{space}`, members only): every link
//! that is out and what came of it, a new one, changing one, sending a later
//! version on it, and taking it back.

use std::cmp::Reverse;
use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use drive_files::links::{self, Activity, Link, Scope, Spot};
use drive_files::projects::{self, TREE};
use drive_files::{space, tree};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{display_name, enc, gate, title_of};
use crate::catalog::Catalog;

/// Who the node's own changes to the links are by.
const AUTHOR: &str = "links";

/// The longest title, name and note, in characters.
const TITLE: usize = 200;
const NAME: usize = 80;
const NOTE: usize = 4_000;

/// Why something was not done: the status, and what to tell whoever asked.
#[derive(Debug, PartialEq)]
struct No(StatusCode, &'static str);

impl IntoResponse for No {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

const NO_LINK: No = No(StatusCode::NOT_FOUND, "There is no such link.");

fn bad(why: &'static str) -> No {
    No(StatusCode::BAD_REQUEST, why)
}

fn unsaved(e: impl std::fmt::Display) -> No {
    tracing::warn!(error = %e, "a change to the links did not save");
    No(StatusCode::INTERNAL_SERVER_ERROR, "That was not saved.")
}

/// Words a member wrote, when they fit.
fn words(raw: &str, most: usize) -> Result<String, No> {
    let said = raw.trim();
    if said.chars().count() > most {
        return Err(bad("That is too long."));
    }
    Ok(said.to_string())
}

/// When a link ends: a time to come, or 0 for never.
fn ends(at: i64) -> Result<i64, No> {
    match at {
        ..=0 => Ok(0),
        at if at <= drive_files::now_ms() => Err(bad("That time has passed.")),
        at => Ok(at),
    }
}

/// A password's hash; `""` for none.
async fn passed(password: String) -> Result<String, No> {
    if password.is_empty() {
        return Ok(password);
    }
    gate::hash(password).await.ok_or(No(
        StatusCode::INTERNAL_SERVER_ERROR,
        "The password could not be kept.",
    ))
}

// ── the list ────────────────────────────────────────────────────────────

/// `GET /links/{space}`: every link of the org, newest first.
pub async fn list(
    UrlPath(org): UrlPath<String>,
    State(c): State<Catalog>,
    headers: HeaderMap,
) -> Response {
    Json(rows(&c, &org, &headers).await).into_response()
}

async fn rows(c: &Catalog, org: &str, headers: &HeaderMap) -> Vec<Value> {
    let (names, old) = c
        .rooms
        .peek(&drive_files::space_doc(org), |d| {
            let all = projects::projects(d);
            let old: Vec<Link> = all
                .iter()
                .flat_map(|p| projects::shares(d, &p.id))
                .map(Link::from)
                .collect();
            let names: HashMap<String, String> = all.into_iter().map(|p| (p.id, p.name)).collect();
            (names, old)
        })
        .await;
    let (address, mut all) = c
        .rooms
        .peek(&links::links_doc(org), |d| {
            let all: Vec<(Link, Activity)> = links::links(d)
                .into_iter()
                .chain(old)
                .map(|l| {
                    let came = links::activity(d, &l.token);
                    (l, came)
                })
                .collect();
            (links::address(d), all)
        })
        .await;
    let address = if address.is_empty() {
        origin(headers)
    } else {
        address
    };
    all.sort_by_key(|(l, _)| Reverse(l.created));
    let now = drive_files::now_ms();
    all.iter()
        .map(|(l, came)| {
            let project = names.get(&l.project).map(String::as_str);
            row(l, came, project, &url_of(&address, org, &l.token), now)
        })
        .collect()
}

/// One link as its org reads it. The password's hash stays here.
fn row(l: &Link, came: &Activity, project: Option<&str>, url: &str, now: i64) -> Value {
    let state = match l.state(now, came.downloads) {
        links::State::Works => "works",
        links::State::Expired => "expired",
        links::State::Used => "used",
        links::State::TakenBack => "taken back",
    };
    json!({
        "token": l.token,
        "url": url,
        "scope": l.scope,
        "title": title_of(l, project),
        "to": l.to,
        "note": l.note,
        "by": l.by,
        "created": l.created,
        "expires": l.expires,
        "limit": l.limit,
        "locked": l.locked(),
        "download": l.download,
        "comments": l.comments,
        "approve": l.approve,
        "keep": l.keep,
        "state": state,
        "old": l.old,
        "activity": came,
    })
}

/// One link of the list, after a change to it.
async fn one(c: &Catalog, org: &str, token: &str, headers: &HeaderMap) -> Response {
    let found = rows(c, org, headers)
        .await
        .into_iter()
        .find(|v| v["token"] == token);
    match found {
        Some(v) => Json(v).into_response(),
        None => NO_LINK.into_response(),
    }
}

// ── the address ─────────────────────────────────────────────────────────

fn url_of(address: &str, org: &str, token: &str) -> String {
    format!("{address}/s/{}/{}", enc(org), enc(token))
}

/// The address a request came to this node by; empty when it does not say.
fn origin(headers: &HeaderMap) -> String {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    let scheme = if gate::is_https(headers) {
        "https"
    } else {
        "http"
    };
    host.map(|h| format!("{scheme}://{h}")).unwrap_or_default()
}

/// The address the org's links open at. The first that opens elsewhere is
/// kept, so a link made at home afterwards has it too.
async fn address(c: &Catalog, org: &str, headers: &HeaderMap) -> String {
    let doc = links::links_doc(org);
    let kept = c.rooms.peek(&doc, links::address).await;
    if !kept.is_empty() {
        return kept;
    }
    let own = origin(headers);
    if links::opens_elsewhere(&own) {
        let kept = c
            .rooms
            .edit(&doc, AUTHOR, |d| links::set_address(d, &own))
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));
        if let Err(e) = kept {
            tracing::warn!(share.space = %org, error = %e, "the address links open at was not kept");
        }
    }
    own
}

// ── a new link ──────────────────────────────────────────────────────────

/// A link to make. Without a password, limit or end it has none.
#[derive(Deserialize)]
#[serde(default)]
pub struct Wanted {
    scope: Scope,
    /// For [`Scope::Project`].
    project: String,
    /// For the other scopes: the location (none for the Drive tree) and
    /// the file or folder in it (`""`: all of the location).
    location: String,
    path: Option<String>,
    title: String,
    to: String,
    note: String,
    /// Only these kinds of a project's files.
    kinds: Vec<String>,
    download: bool,
    comments: bool,
    approve: bool,
    keep: bool,
    expires: i64,
    password: String,
    limit: i64,
    by: String,
}

impl Default for Wanted {
    fn default() -> Wanted {
        Wanted {
            scope: Scope::Project,
            project: String::new(),
            location: String::new(),
            path: None,
            title: String::new(),
            to: String::new(),
            note: String::new(),
            kinds: Vec::new(),
            download: true,
            comments: false,
            approve: false,
            keep: false,
            expires: drive_files::now_ms() + 30 * 86_400_000,
            password: String::new(),
            limit: 0,
            by: String::new(),
        }
    }
}

/// `POST /links/{space}`: makes a link; its token and address, and whether
/// that address opens elsewhere than here.
pub async fn make(
    UrlPath(org): UrlPath<String>,
    State(c): State<Catalog>,
    headers: HeaderMap,
    Json(w): Json<Wanted>,
) -> Response {
    let token = match made(&c, &org, w).await {
        Ok(token) => token,
        Err(no) => return no.into_response(),
    };
    let address = address(&c, &org, &headers).await;
    let said = json!({
        "token": token,
        "url": url_of(&address, &org, &token),
        "elsewhere": links::opens_elsewhere(&address),
    });
    (StatusCode::CREATED, Json(said)).into_response()
}

async fn made(c: &Catalog, org: &str, w: Wanted) -> Result<String, No> {
    let (scope, at) = match w.scope {
        Scope::Project => (Scope::Project, Spot::default()),
        scope => {
            let path = w.path.as_deref();
            let path = path.ok_or(bad("Say which file or folder."))?;
            let location = match scope {
                Scope::Tree => TREE,
                _ => w.location.as_str(),
            };
            let at = place(c, org, location, path).await?;
            (if at.in_tree() { Scope::Tree } else { scope }, at)
        }
    };
    if scope == Scope::Project && !has_project(c, org, &w.project).await {
        return Err(No(StatusCode::NOT_FOUND, "There is no such project."));
    }
    let mut link = Link {
        token: gate::hex(&gate::random::<16>()),
        scope,
        project: match scope {
            Scope::Project => w.project,
            _ => String::new(),
        },
        at,
        title: words(&w.title, TITLE)?,
        to: words(&w.to, NAME)?,
        note: words(&w.note, NOTE)?,
        kinds: w
            .kinds
            .iter()
            .flat_map(|k| k.split_whitespace())
            .map(str::to_string)
            .collect(),
        created: drive_files::now_ms(),
        by: display_name(&w.by),
        download: w.download,
        comments: w.comments,
        approve: w.approve,
        keep: w.keep && scope == Scope::Project,
        expires: ends(w.expires)?,
        pass: passed(w.password).await?,
        limit: w.limit.max(0),
        ..Link::default()
    };
    if let Some(id) = tree_id(c, org, &link.at).await? {
        link.tree_ids.insert(link.at.path.clone(), id);
    }
    c.rooms
        .edit(&links::links_doc(org), AUTHOR, |d| links::put(d, &link))
        .await
        .map_err(unsaved)?
        .map_err(unsaved)?;
    tracing::info!(share.space = %org, share.link = %links::id_of(&link.token), share.scope = scope.as_str(), "a link was made");
    Ok(link.token)
}

async fn has_project(c: &Catalog, org: &str, id: &str) -> bool {
    c.rooms
        .peek(&drive_files::space_doc(org), |d| {
            projects::projects(d).iter().any(|p| p.id == id)
        })
        .await
}

async fn tree_id(c: &Catalog, org: &str, spot: &Spot) -> Result<Option<String>, No> {
    if !spot.in_tree() {
        return Ok(None);
    }
    c.rooms
        .peek(&drive_files::files_doc(org), |d| {
            let e = tree::resolve(d, &spot.path).flatten()?;
            (!tree::in_trash(d, e.id)).then(|| tree::id_string(e.id))
        })
        .await
        .map(Some)
        .ok_or_else(|| bad("That item is no longer available."))
}

/// A file or folder that can be sent: named without `..`, and there: in the
/// Drive tree, or in the index of one of the org's locations (a folder, with
/// files in it).
async fn place(c: &Catalog, org: &str, location: &str, path: &str) -> Result<Spot, No> {
    let spot = Spot {
        location: location.to_string(),
        path: path.trim_matches('/').to_string(),
    };
    if !Link::may_offer(&spot) || (spot.in_tree() && spot.path.is_empty()) {
        return Err(bad("That is not a file or folder that can be sent."));
    }
    let there = if spot.in_tree() {
        c.rooms
            .peek(&drive_files::files_doc(org), |d| {
                matches!(tree::resolve(d, &spot.path), Some(Some(_)))
            })
            .await
    } else {
        is_indexed(c, org, &spot).await.map_err(|e| {
            tracing::warn!(share.space = %org, error = %e, "the index could not be read for a link");
            No(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The index could not be read.",
            )
        })?
    };
    if there {
        Ok(spot)
    } else {
        Err(No(
            StatusCode::NOT_FOUND,
            "There is no such file or folder.",
        ))
    }
}

async fn is_indexed(c: &Catalog, org: &str, spot: &Spot) -> turso::Result<bool> {
    let known = c
        .rooms
        .peek(&drive_files::space_doc(org), |d| {
            space::locations(d).iter().any(|l| l.id == spot.location)
        })
        .await;
    if !known {
        return Ok(false);
    }
    let store = &c.rooms.store;
    let entry = store.entry(org, &spot.location, &spot.path).await?;
    if entry.is_some_and(|f| !f.dir) {
        return Ok(true);
    }
    let files = store.under(org, &spot.location, &spot.path).await?;
    Ok(!files.is_empty())
}

// ── changing one ────────────────────────────────────────────────────────

/// What to change of a link; what is not said stays as it is.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct Change {
    title: Option<String>,
    to: Option<String>,
    note: Option<String>,
    download: Option<bool>,
    comments: Option<bool>,
    approve: Option<bool>,
    keep: Option<bool>,
    expires: Option<i64>,
    /// `""`: takes it off.
    password: Option<String>,
    limit: Option<i64>,
}

impl Change {
    /// The same, checked, its password hashed.
    async fn checked(self) -> Result<Change, No> {
        let fits = |s: Option<String>, most| s.map(|s| words(&s, most)).transpose();
        Ok(Change {
            title: fits(self.title, TITLE)?,
            to: fits(self.to, NAME)?,
            note: fits(self.note, NOTE)?,
            expires: self.expires.map(ends).transpose()?,
            password: match self.password {
                Some(p) => Some(passed(p).await?),
                None => None,
            },
            limit: self.limit.map(|n| n.max(0)),
            ..self
        })
    }

    fn onto(self, l: &mut Link) {
        fn set<T>(to: &mut T, said: Option<T>) {
            if let Some(said) = said {
                *to = said;
            }
        }
        set(&mut l.title, self.title);
        set(&mut l.to, self.to);
        set(&mut l.note, self.note);
        set(&mut l.download, self.download);
        set(&mut l.comments, self.comments);
        set(&mut l.approve, self.approve);
        if l.scope == Scope::Project {
            set(&mut l.keep, self.keep);
        }
        set(&mut l.expires, self.expires);
        set(&mut l.pass, self.password);
        set(&mut l.limit, self.limit);
    }
}

/// `POST /links/{space}/{token}`: changes some of a link; it, as the list
/// has it.
pub async fn change(
    UrlPath((org, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    headers: HeaderMap,
    Json(x): Json<Change>,
) -> Response {
    match changed(&c, &org, &token, x).await {
        Ok(()) => one(&c, &org, &token, &headers).await,
        Err(no) => no.into_response(),
    }
}

async fn changed(c: &Catalog, org: &str, token: &str, x: Change) -> Result<(), No> {
    kept(c, org, token).await?;
    let x = x.checked().await?;
    c.rooms
        .edit(&links::links_doc(org), AUTHOR, |d| {
            let Some(mut l) = links::link(d, token) else {
                return Ok(());
            };
            x.onto(&mut l);
            links::put(d, &l)
        })
        .await
        .map_err(unsaved)?
        .map_err(unsaved)
}

/// The link, when it is one that can be changed: a share of the registry
/// can only be taken back.
async fn kept(c: &Catalog, org: &str, token: &str) -> Result<Link, No> {
    let link = c
        .rooms
        .peek(&links::links_doc(org), |d| links::link(d, token))
        .await;
    if let Some(link) = link {
        return Ok(link);
    }
    Err(if is_share(c, org, token).await {
        No(
            StatusCode::CONFLICT,
            "An older link cannot be changed. Take it back and make a new one.",
        )
    } else {
        NO_LINK
    })
}

async fn is_share(c: &Catalog, org: &str, token: &str) -> bool {
    c.rooms
        .peek(&drive_files::space_doc(org), |d| {
            projects::share(d, token).is_some()
        })
        .await
}

/// A later version of what a link sent.
#[derive(Deserialize)]
pub struct Version {
    location: String,
    path: String,
}

/// `POST /links/{space}/{token}/version`: sends a later version on the same
/// link; it, as the list has it.
pub async fn version(
    UrlPath((org, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    headers: HeaderMap,
    Json(v): Json<Version>,
) -> Response {
    match added(&c, &org, &token, &v).await {
        Ok(()) => one(&c, &org, &token, &headers).await,
        Err(no) => no.into_response(),
    }
}

async fn added(c: &Catalog, org: &str, token: &str, v: &Version) -> Result<(), No> {
    let link = kept(c, org, token).await?;
    if link.scope == Scope::Project {
        return Err(bad("A project's link shows its files as they are."));
    }
    let spot = place(c, org, &v.location, &v.path).await?;
    let id = tree_id(c, org, &spot).await?;
    if link.spots().contains(&&spot) {
        if let Some(bound) = link.tree_ids.get(&spot.path)
            && id.as_ref().is_some_and(|id| id != bound)
        {
            return Err(bad(
                "An earlier version used that name. Rename this file and try again.",
            ));
        }
        return Ok(());
    }
    if id
        .as_ref()
        .is_some_and(|id| link.tree_ids.values().any(|bound| bound == id))
    {
        return Ok(());
    }
    c.rooms
        .edit(&links::links_doc(org), AUTHOR, |d| {
            if let Some(id) = id
                && let Some(mut l) = links::link(d, token)
            {
                l.tree_ids.insert(spot.path.clone(), id);
                links::put(d, &l)?;
            }
            links::add_version(d, token, &spot)
        })
        .await
        .map_err(unsaved)?
        .map_err(unsaved)?;
    tracing::info!(share.space = %org, share.link = %links::id_of(token), "a later version was sent on a link");
    Ok(())
}

// ── taking one back ─────────────────────────────────────────────────────

/// `DELETE /links/{space}/{token}[?forget=1]`: takes a link back (its record
/// stays, so its holder reads that it was), or forgets it and all that came
/// of it. A share of the registry leaves it.
pub async fn take_back(
    UrlPath((org, token)): UrlPath<(String, String)>,
    State(c): State<Catalog>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let forget = q.get("forget").is_some_and(|v| v == "1" || v == "true");
    c.rooms
        .endings
        .begin(super::stream::Kind::File, &org, &token);
    tokio::spawn(save_end(c, org, token, forget))
        .await
        .unwrap_or_else(|_| unsaved("could not store End").into_response())
}

async fn save_end(c: Catalog, org: String, token: String, forget: bool) -> Response {
    let ends = &c.rooms.endings;
    let kind = super::stream::Kind::File;
    match taken_back(&c, &org, &token, forget).await {
        Ok(()) => {
            if !c.rooms.sync.flush_document(&links::links_doc(&org)).await
                || !c
                    .rooms
                    .sync
                    .flush_document(&drive_files::space_doc(&org))
                    .await
            {
                return unsaved("could not store End").into_response();
            }
            ends.finish(kind, &org, &token);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(no) => {
            if no == NO_LINK {
                ends.finish(kind, &org, &token);
            }
            no.into_response()
        }
    }
}

async fn taken_back(c: &Catalog, org: &str, token: &str, forget: bool) -> Result<(), No> {
    let doc = links::links_doc(org);
    let (link, came) = c
        .rooms
        .peek(&doc, |d| {
            (
                links::link(d, token),
                links::activity(d, token) != Activity::default(),
            )
        })
        .await;
    let old = link.is_none() && is_share(c, org, token).await;
    match link {
        None if !old => return Err(NO_LINK),
        // It keeps the day it was first taken back.
        Some(l) if l.revoked > 0 && !forget => return Ok(()),
        _ => {}
    }
    if old {
        c.rooms
            .edit(&drive_files::space_doc(org), AUTHOR, |d| {
                projects::remove_share(d, token)
            })
            .await
            .map_err(unsaved)?
            .map_err(unsaved)?;
    }
    if !old || came {
        c.rooms
            .edit(&doc, AUTHOR, |d| {
                if old || forget {
                    links::forget(d, token)
                } else {
                    links::take_back(d, token, drive_files::now_ms())
                }
            })
            .await
            .map_err(unsaved)?
            .map_err(unsaved)?;
    }
    tracing::info!(share.space = %org, share.link = %links::id_of(token), share.forgotten = old || forget, "a link was taken back");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn a_links_address_is_the_one_the_node_was_asked_at() {
        let home = asked(&[("host", "127.0.0.1:8096")]);
        assert_eq!(origin(&home), "http://127.0.0.1:8096");
        let away = asked(&[
            ("host", "drive.example.com"),
            ("x-forwarded-proto", "https"),
        ]);
        assert_eq!(origin(&away), "https://drive.example.com");
        assert_eq!(origin(&HeaderMap::new()), "");
        assert_eq!(
            url_of("https://drive.example.com", "the band", "abc"),
            "https://drive.example.com/s/the%20band/abc"
        );
    }

    #[test]
    fn a_name_is_without_its_address() {
        for (said, name) in [
            ("Sam", "Sam"),
            ("sam@example.com", "sam"),
            ("Sam Reed <sam@example.com>", "Sam Reed"),
            (" ", ""),
        ] {
            assert_eq!(display_name(said), name);
        }
    }

    #[tokio::test]
    async fn a_change_is_only_what_was_said() {
        let x: Change = serde_json::from_str(r#"{"to":" Dana ","limit":-3,"expires":0}"#).unwrap();
        let mut l = Link {
            title: "Mix v1".into(),
            expires: 5,
            limit: 2,
            download: true,
            ..Link::default()
        };
        x.checked().await.unwrap().onto(&mut l);
        let want = Link {
            title: "Mix v1".into(),
            to: "Dana".into(),
            download: true,
            ..Link::default()
        };
        assert_eq!(l, want);
        let long: Change = serde_json::from_value(json!({ "to": "x".repeat(81) })).unwrap();
        assert!(long.checked().await.is_err());
        let past: Change = serde_json::from_str(r#"{"expires":5}"#).unwrap();
        assert!(past.checked().await.is_err());
    }
}
