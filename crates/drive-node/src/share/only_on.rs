//! `GET /only-on?space=&project=&kinds=`: what of a project's share link is
//! on one computer only, so whoever makes the link sees whose files can be
//! had only while that computer is on. `kinds` (comma-separated) as the
//! link's; none: every file. For the org's members ([`crate::guard`]).

use std::collections::{BTreeMap, HashSet};

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use drive_files::projects::{self, Level, Part, Share};
use serde::Serialize;

use super::{Resolved, offered};
use crate::catalog::{Catalog, Q, fail, q};
use crate::store::Found;

/// The files one computer alone has.
#[derive(Debug, Default, Serialize)]
struct OnlyOn {
    /// The computer's name.
    name: String,
    files: usize,
    bytes: i64,
    online: bool,
    /// Another org's computer: this org's links cannot keep its files on
    /// the server.
    lent: bool,
}

pub async fn only_on(
    State(c): State<Catalog>,
    Query(p): Q,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let (space_id, id) = (q(&p, "space"), q(&p, "project"));
    let project = c
        .rooms
        .peek(&drive_files::space_doc(space_id), projects::projects)
        .await
        .into_iter()
        .find(|x| x.id == id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let kinds = q(&p, "kinds").split(',').filter(|k| !k.is_empty());
    let link = link_of(id, kinds.map(str::to_string).collect());
    let r = offered(&c, space_id, link, project).await?;
    let mut by_device: BTreeMap<(String, String), OnlyOn> = BTreeMap::new();
    for (part, f) in &r.files {
        if part.in_tree() || r.kept(part, f).is_some() {
            continue;
        }
        let Some(device) = only_holder(&c, &r, part, f).await? else {
            continue;
        };
        let org = r.space_of(part);
        let on = by_device
            .entry((org.to_string(), device.clone()))
            .or_default();
        on.files += 1;
        on.bytes += f.size.max(0);
        if on.files == 1 {
            on.online = r.view(part).is_some_and(|v| v.online.contains(&device));
            on.lent = org != space_id;
            on.name = device_name(&r, part, &device);
        }
    }
    let mut only: Vec<OnlyOn> = by_device.into_values().collect();
    only.sort_by_key(|x| std::cmp::Reverse(x.bytes));
    Ok(Json(serde_json::json!({ "only_on": only })))
}

/// A link of the project as it would be made now, given to nobody.
fn link_of(project: &str, kinds: Vec<String>) -> Share {
    Share {
        token: String::new(),
        project: project.to_string(),
        kinds,
        created: 0,
        by: String::new(),
        download: true,
        comments: false,
        level: Level::View,
        person: String::new(),
        expires: 0,
        keep: false,
    }
}

/// The one computer that has a file; `None` when another has it too, or
/// the one is a storage server, which stays on.
async fn only_holder(
    c: &Catalog,
    r: &Resolved,
    part: &Part,
    f: &Found,
) -> Result<Option<String>, StatusCode> {
    let Some(v) = r.view(part) else {
        return Ok(None);
    };
    let mut at = vec![part.location.clone()];
    if !f.sampled.is_empty() {
        let copies = c
            .rooms
            .store
            .copies(r.space_of(part), &f.sampled, f.size)
            .await
            .map_err(fail)?;
        at.extend(copies.into_iter().map(|x| x.location));
    }
    let devices: HashSet<&String> = at
        .iter()
        .filter_map(|l| v.locations.get(l))
        .map(|(device, _, _)| device)
        .collect();
    let mut devices = devices.into_iter();
    Ok(match (devices.next(), devices.next()) {
        (Some(one), None) if !v.servers.contains(one) => Some(one.clone()),
        _ => None,
    })
}

/// The name of a computer with a location of the part's org; its id when
/// it has none.
fn device_name(r: &Resolved, part: &Part, device: &str) -> String {
    r.view(part)
        .and_then(|v| v.locations.values().find(|(d, _, _)| d == device))
        .map(|(_, _, name)| name.clone())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| device.to_string())
}
