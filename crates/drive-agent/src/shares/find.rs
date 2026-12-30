//! What a PATH names: the one file, folder or project a link will offer.

use std::path::Path;

use drive_files::links::{Link, Scope, Spot};
use drive_files::space::{self, Location};
use drive_files::{adopt, projects, tree};

use crate::agent::Agent;
use crate::disks;

/// What a link will offer: exactly what was named.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Place {
    pub scope: Scope,
    /// The project's id, for [`Scope::Project`].
    pub project: String,
    /// The file or folder, for the other scopes.
    pub at: Spot,
    /// Its own name.
    pub name: String,
}

/// The place a name means, as the MCP tools name things (`drive:PATH`,
/// `LOCATION:PATH`, `project:NAME`), or a path here: on this computer's
/// disks, in the Drive's mount, or in the Drive itself.
pub(super) async fn find(a: &Agent, name: &str) -> Result<Place, String> {
    if let Some(path) = name.strip_prefix("drive:") {
        return in_tree(a, path).await;
    }
    if let Some(project) = name.strip_prefix("project:") {
        return a_project(a, project);
    }
    if let Some((location, path)) = name.split_once(':')
        && let Some(loc) = a_location(a, location)
    {
        return in_location(a, loc, path.trim_matches('/')).await;
    }
    let local = std::path::absolute(name).map_err(|e| format!("{name}: {e}"))?;
    if in_mount(a, &local).is_some() || local.exists() {
        return on_this_computer(a, &local).await;
    }
    let known = matches!(
        adopt::place(&a.adoptions(), name),
        adopt::Place::Inside { .. }
    ) || tree::resolve(&a.files, name).is_some();
    if !known {
        return Err(format!(
            "{name}: not a file here, a path in the Drive, LOCATION:PATH or project:NAME"
        ));
    }
    in_tree(a, name).await
}

fn a_project(a: &Agent, name: &str) -> Result<Place, String> {
    let p = projects::projects(&a.space)
        .into_iter()
        .find(|p| p.id == name || p.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("no project {name}"))?;
    Ok(Place {
        scope: Scope::Project,
        project: p.id,
        at: Spot::default(),
        name: p.name,
    })
}

/// A location by id or name; of two with one name, this computer's.
fn a_location(a: &Agent, name: &str) -> Option<Location> {
    let me = a.device_id();
    space::locations(&a.space)
        .into_iter()
        .filter(|l| l.id == name || l.name.eq_ignore_ascii_case(name))
        .min_by_key(|l| l.device != me)
}

/// A path of the Drive: an adopted folder's is its location's
/// (docs/adopt.md), any other the tree's.
async fn in_tree(a: &Agent, path: &str) -> Result<Place, String> {
    let path = path.trim_matches('/');
    let adoptions = a.adoptions();
    if let adopt::Place::Inside { adoption, rel } = adopt::place(&adoptions, path) {
        let loc = space::locations(&a.space)
            .into_iter()
            .find(|l| l.id == adoption.location)
            .ok_or_else(|| format!("{path}: its folder is not indexed any more"))?;
        return in_location(a, loc, &adopt::join(&adoption.sub, &rel)).await;
    }
    match tree::resolve(&a.files, path) {
        Some(Some(e)) => Ok(Place {
            scope: Scope::Tree,
            project: String::new(),
            at: Spot::tree(tree::path_of(&a.files, e.id)),
            name: e.name,
        }),
        Some(None) => Err("name a file or folder of the Drive, not all of it".into()),
        None => Err(format!("no {path} in the Drive")),
    }
}

/// A path of a location. This computer's own index says what Drive knows
/// of here; for another computer's the node looks.
async fn in_location(a: &Agent, loc: Location, path: &str) -> Result<Place, String> {
    let at = Spot {
        location: loc.id.clone(),
        path: path.to_string(),
    };
    if !Link::may_offer(&at) {
        return Err(format!("{path}: name a path inside {}", loc.name));
    }
    let mine = loc.device == a.device_id();
    if mine && !path.is_empty() && matches!(a.index_db.get(&loc.id, path).await, Ok(None)) {
        return Err(format!(
            "{path} is not indexed yet in {name}; `drive index {name}` does it now",
            name = loc.name
        ));
    }
    let name = match path {
        "" => loc.name,
        _ => at.name().to_string(),
    };
    Ok(Place {
        scope: Scope::Path,
        project: String::new(),
        at,
        name,
    })
}

/// A path on this computer: in the Drive's mount, or on a disk inside one
/// of its indexed locations (the deepest).
async fn on_this_computer(a: &Agent, path: &Path) -> Result<Place, String> {
    if let Some(rel) = in_mount(a, path) {
        return in_the_mount(a, &rel).await;
    }
    let real = std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Some(rel) = in_mount(a, &real) {
        return in_the_mount(a, &rel).await;
    }
    let loc = a
        .my_locations()
        .into_iter()
        .filter(|l| l.storage.is_empty() && real.starts_with(&l.path))
        .max_by_key(|l| l.path.len())
        .ok_or_else(|| {
            format!(
                "{} is not in a folder Drive indexes; `drive location add NAME FOLDER` adds one",
                real.display()
            )
        })?;
    let rel = real
        .strip_prefix(&loc.path)
        .map_err(|e| e.to_string())?
        .to_string_lossy()
        .into_owned();
    in_location(a, loc, &rel).await
}

/// A path's place in this space's mount, from the mount table alone (the
/// mount is not asked).
fn in_mount(a: &Agent, path: &Path) -> Option<String> {
    let disk = disks::holding(path)?;
    let rel = path.strip_prefix(&disk.mount).ok()?.to_string_lossy();
    let (kind, space) = disk.name.split_once(':')?;
    if space != a.cfg.lock().expect("cfg").space {
        return None;
    }
    match kind {
        "drive" => Some(rel.into_owned()),
        // The devices alone (`drive mount --computers`).
        "drive-devices" => Some(format!("Devices/{rel}")),
        _ => None,
    }
}

/// A path of the mount: the Drive's own, or a computer's under `Devices/`.
async fn in_the_mount(a: &Agent, rel: &str) -> Result<Place, String> {
    let Some((device, location, path)) = of_a_device(rel) else {
        return in_tree(a, rel).await;
    };
    let id = space::devices(&a.space)
        .into_iter()
        .find(|d| d.name == device)
        .map(|d| d.id);
    let loc = space::locations(&a.space)
        .into_iter()
        .find(|l| Some(&l.device) == id.as_ref() && l.name == location)
        .ok_or_else(|| format!("no folder {location} of {device}: name it LOCATION:PATH"))?;
    in_location(a, loc, path).await
}

/// `Devices/<device>/Locations/<location>/<path>` as (device, location, path).
pub(super) fn of_a_device(rel: &str) -> Option<(&str, &str, &str)> {
    let mut parts = rel.strip_prefix("Devices/")?.splitn(4, '/');
    let (device, kind, location) = (parts.next()?, parts.next()?, parts.next()?);
    (kind == "Locations").then(|| (device, location, parts.next().unwrap_or("")))
}
