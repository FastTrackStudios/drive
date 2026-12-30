//! "Keep in Drive": a folder browsed on this device from the Drive app,
//! put in the Drive where it is (docs/working-copies.md). It ends as
//! `drive adopt` and then `drive own` leave it; nothing on disk is moved
//! or changed.
//!
//! The browse request ([`Agent::ask_to_keep`]) only checks the folder and
//! its place, and is answered at once; the daemon then does it ([`run`]),
//! which may take hours. Whoever asks may be far from this computer, so
//! more is refused than on the command line: anything in or around what
//! Drive has on this disk already, a storage's folder, whole disks, the
//! home folder and the system's own.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use drive_files::placement::under;
use drive_files::{adopt, space, tree, working};
use tokio::sync::mpsc;

use crate::agent::Agent;
use crate::browse::Rules;
use crate::working::walk::walk_disk;

/// Folders of the operating system, on any of them.
const SYSTEM: &[&str] = &[
    "/Applications",
    "/Library",
    "/System",
    "/bin",
    "/boot",
    "/etc",
    "/lib",
    "/lib32",
    "/lib64",
    "/nix",
    "/opt",
    "/private/etc",
    "/run/user",
    "/sbin",
    "/usr",
    "/var",
];

/// The folders asked for: waiting for [`run`], or on their way in.
#[derive(Default)]
pub(crate) struct Asked(Mutex<Vec<Keep>>);

#[derive(Clone, Debug, PartialEq)]
struct Keep {
    /// The folder on this disk.
    folder: PathBuf,
    /// Its path in the Drive.
    at: String,
    /// It is adopted there already: only to be owned.
    adopted: bool,
    begun: bool,
}

/// One folder on its way in: no longer asked for once this goes, however
/// the work ended.
struct Begun<'a> {
    asked: &'a Asked,
    keep: Keep,
}

impl Asked {
    fn begin(&self) -> Option<Begun<'_>> {
        let mut waiting = self.0.lock().expect("asked");
        let next = waiting.iter_mut().find(|k| !k.begun)?;
        next.begun = true;
        Some(Begun {
            asked: self,
            keep: next.clone(),
        })
    }
}

impl Drop for Begun<'_> {
    fn drop(&mut self) {
        if let Ok(mut asked) = self.asked.0.lock() {
            asked.retain(|k| k.folder != self.keep.folder);
        }
    }
}

/// A folder on this disk that Drive has already.
#[derive(Clone, Debug, PartialEq)]
struct Had {
    folder: PathBuf,
    what: What,
}

#[derive(Clone, Debug, PartialEq)]
enum What {
    /// A working copy (or on its way to be one), at this path in the Drive.
    Kept(String),
    /// Adopted at this path.
    Adopted(String),
    /// A location, by its name.
    Location(String),
    /// A storage's folder, by the storage's name.
    Storage(String),
}

impl What {
    fn said(&self) -> String {
        match self {
            What::Kept(at) | What::Adopted(at) => format!("a folder that is in the Drive at {at}"),
            What::Location(name) => format!("the location {name}"),
            What::Storage(name) => format!("the storage {name}"),
        }
    }
}

/// What is left to do for a folder to be in the Drive.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Left {
    Nothing,
    /// Adopted there already.
    Own,
    AdoptAndOwn,
}

/// What is left to do for `folder` to be in the Drive at `at`, beside what
/// Drive `had` on this disk; `Err` says why it cannot be.
fn left_to_do(folder: &Path, at: &str, had: &[Had]) -> Result<Left, String> {
    let (this, others): (Vec<&Had>, Vec<&Had>) = had.iter().partition(|h| h.folder == folder);
    let is = |what: What| this.iter().any(|h| h.what == what);
    if is(What::Kept(at.into())) {
        return Ok(Left::Nothing);
    }
    let adopted = is(What::Adopted(at.into()));
    for h in &this {
        match &h.what {
            What::Location(_) => {}
            What::Adopted(_) if adopted => {}
            What::Kept(there) | What::Adopted(there) => {
                return Err(format!("this folder is in the Drive already, at {there}"));
            }
            What::Storage(name) => return Err(format!("this is the storage {name}'s folder")),
        }
    }
    for h in others {
        // An adopted folder may be one inside a location.
        if adopted && matches!(h.what, What::Location(_)) {
            continue;
        }
        if folder.starts_with(&h.folder) {
            return Err(format!("this folder is inside {}", h.what.said()));
        }
        if h.folder.starts_with(folder) {
            return Err(format!("this folder holds {}", h.what.said()));
        }
    }
    Ok(if adopted {
        Left::Own
    } else {
        Left::AdoptAndOwn
    })
}

/// Why `folder` is none to keep, whoever asks.
fn never_kept(folder: &Path, rules: &Rules, home: Option<&Path>) -> Option<&'static str> {
    let holds = |p: &Path| p.starts_with(folder);
    if rules.roots.iter().any(|r| holds(Path::new(r))) || home.is_some_and(holds) {
        return Some("choose a folder inside it: a whole disk or home folder is not kept");
    }
    if SYSTEM
        .iter()
        .any(|s| folder.starts_with(s) || holds(Path::new(s)))
    {
        return Some("this is a system folder");
    }
    if rules.deny.iter().any(|d| holds(d)) {
        return Some("this folder holds Drive's own files");
    }
    None
}

impl Agent {
    /// Whether `folder` (resolved, as everything browsed is) can be put in
    /// the Drive at `at`; it then will be ([`run`]). The answer is its path
    /// there. Asked again, while that is being done or later, the answer is
    /// the same and nothing is done twice.
    pub(crate) fn ask_to_keep(
        &self,
        rules: &Rules,
        folder: PathBuf,
        at: &str,
    ) -> Result<String, String> {
        let at = adopt::logical_path(at)?;
        let home = std::env::var_os("HOME").and_then(|h| std::fs::canonicalize(h).ok());
        if let Some(why) = never_kept(&folder, rules, home.as_deref()) {
            return Err(why.into());
        }
        let mut asked = self.keeping.0.lock().expect("asked");
        let left = left_to_do(&folder, &at, &self.had(&asked))?;
        if left == Left::Nothing {
            return Ok(at);
        }
        if left == Left::AdoptAndOwn {
            if crate::adopt::on_drive_mount(&folder) {
                return Err("this folder is in a Drive mount already".into());
            }
            if let Some(why) = self.no_room_at(&at, &asked) {
                return Err(why);
            }
        }
        asked.push(Keep {
            folder,
            at: at.clone(),
            adopted: left == Left::Own,
            begun: false,
        });
        Ok(at)
    }

    /// The folders on this disk that Drive has already.
    fn had(&self, asked: &[Keep]) -> Vec<Had> {
        let me = self.device_id();
        let mut had: Vec<Had> = asked
            .iter()
            .map(|k| Had {
                folder: k.folder.clone(),
                what: What::Kept(k.at.clone()),
            })
            .collect();
        for w in self.my_working_copies() {
            let at = tree::parse_id(&w.root).map(|id| tree::path_of(&self.files, id));
            if let Ok(folder) = self.working_folder(&w) {
                let what = What::Kept(at.unwrap_or_default());
                had.push(Had { folder, what });
            }
        }
        let mut locations = self.my_locations();
        locations.retain(|l| l.storage.is_empty());
        for a in self.adoptions() {
            if let Some(l) = locations.iter().find(|l| l.id == a.location) {
                let folder = Path::new(&l.path).join(&a.sub);
                let what = What::Adopted(a.at);
                had.push(Had { folder, what });
            }
        }
        had.extend(locations.into_iter().map(|l| Had {
            folder: PathBuf::from(l.path),
            what: What::Location(l.name),
        }));
        let storages = space::storages(&self.space);
        for s in storages {
            if s.device == me && s.scheme == "fs" {
                let folder = std::fs::canonicalize(&s.location);
                let folder = folder.unwrap_or_else(|_| PathBuf::from(&s.location));
                let what = What::Storage(s.name);
                had.push(Had { folder, what });
            }
        }
        // (Everything is inside an empty path.)
        had.retain(|h| h.folder.is_absolute());
        had
    }

    /// Why no folder can be put in the Drive at `at`, if none can.
    fn no_room_at(&self, at: &str, asked: &[Keep]) -> Option<String> {
        let other = |k: &&Keep| under(at, &k.at) || under(&k.at, at);
        if let Some(k) = asked.iter().find(other) {
            return Some(format!("{} is being put in the Drive now", k.at));
        }
        if let Some(why) = adopt::conflict(&self.adoptions(), at) {
            return Some(why);
        }
        let working = working::working_copies(&self.space);
        let mut way = String::new();
        for name in at.split('/') {
            way = adopt::join(&way, name);
            let Some(Some(e)) = tree::resolve(&self.files, &way) else {
                return None;
            };
            if way == at {
                return Some(format!("the Drive has {at} already"));
            }
            if !e.dir {
                return Some(format!("{way} is a file in the Drive"));
            }
            // What is put in there would be copied to that computer too.
            let id = tree::id_string(e.id);
            if let Some(w) = working.iter().find(|w| w.root == id) {
                let device = self.device_named(&w.device);
                return Some(format!("{way} is a folder on {device}'s disk"));
            }
        }
        None
    }

    /// How much of the working copy at `at` in the Drive is not in the tree
    /// yet: its files, and their bytes. `None`: there is no such working
    /// copy here, or its folder cannot be read.
    pub(crate) async fn left_to_send(&self, at: &str) -> Option<(usize, u64)> {
        let root = tree::id_string(tree::resolve(&self.files, at)??.id);
        let mut mine = self.my_working_copies().into_iter();
        let folder = self.working_folder(&mine.find(|w| w.root == root)?).ok()?;
        let disk = tokio::task::spawn_blocking(move || walk_disk(&folder))
            .await
            .ok()?
            .ok()?;
        let in_tree = tree::files_under(&self.files, at);
        let sent: HashSet<&str> = in_tree
            .iter()
            .filter(|(_, e)| !e.hash.is_empty() || !e.page.is_empty())
            .filter_map(|(path, _)| path.strip_prefix(at)?.strip_prefix('/'))
            .collect();
        let left = disk
            .files
            .iter()
            .filter(|(rel, _)| !sent.contains(rel.as_str()));
        Some(left.fold((0, 0), |(n, bytes), (_, f)| (n + 1, bytes + f.size)))
    }

    fn device_named(&self, id: &str) -> String {
        space::devices(&self.space)
            .into_iter()
            .find(|d| d.id == id)
            .map_or_else(|| id.to_string(), |d| d.name)
    }
}

/// Put a folder that was asked for in the Drive: adopted, then owned. One
/// that became a location for it is indexed beside its first sync, which
/// may take hours.
pub(crate) async fn run(
    a: &Agent,
    indexing: &tokio::sync::Mutex<()>,
    fresh: &mpsc::UnboundedSender<String>,
) {
    let Some(begun) = a.keeping.begin() else {
        return;
    };
    let Keep {
        folder,
        at,
        adopted,
        ..
    } = &begun.keep;
    let new = if *adopted {
        None
    } else {
        match a.map_folder(folder, at) {
            Ok(done) => done.new_location.then_some(done.location),
            Err(e) => {
                tracing::warn!(keep.at = %at, error = %e, "a folder asked for from the app was not put in the Drive");
                return;
            }
        }
    };
    let index = async {
        if let Some(loc) = &new {
            crate::daemon::index_new(a, indexing, fresh, loc).await;
        }
    };
    let own = async {
        match a.own(at).await {
            Ok((w, done)) => tracing::info!(
                working.root = %w.root,
                working.up = done.up,
                working.errors = done.errors.len(),
                "a folder asked for from the app is in the Drive"
            ),
            Err(e) => {
                tracing::warn!(keep.at = %at, error = %e, "a folder asked for from the app is adopted, not owned");
            }
        }
    };
    tokio::join!(own, index);
}

#[cfg(test)]
mod tests;
