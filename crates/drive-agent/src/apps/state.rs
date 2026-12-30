//! Where a file is saved (docs/app-files.md, "Where the file is"): only on
//! this disk, on its way to the Drive, there already, or on a computer that
//! has not sent it.
//!
//! All of it is read from what this agent has (the tree, who holds a blob,
//! the queue of blobs to send, the files on this disk): no other computer
//! is asked, so an answer never waits. What a connection follows is looked
//! at every second, by one task for all of its files.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use drive_files::space::Location;
use drive_files::{adopt, space, tree};
use drive_local::proto::Event;
use drive_local::{SaveState, SaveStatus};
use loro::LoroDoc;

use super::cache::valid_hash;
use super::{Apps, ConnCtx, json};
use crate::adopt::Spot;
use crate::pending::Item;
use crate::working::disk_now;

/// How often what a connection follows is looked at.
const EVERY: Duration = Duration::from_secs(1);

/// A file's state, and the names of the computers that have it.
type Look = (SaveState, Vec<String>);

/// Whether an entry is a file with bytes of its own, not in the Trash.
pub(super) fn plain_file(files: &LoroDoc, e: &tree::Entry) -> Result<(), String> {
    if tree::in_trash(files, e.id) {
        return Err(format!("{} is in the Trash", e.name));
    }
    if e.dir {
        return Err(format!("{} is a folder", e.name));
    }
    if !e.page.is_empty() {
        return Err(format!(
            "{} is a page: its text is kept as it is written, not as a file",
            e.name
        ));
    }
    Ok(())
}

impl Apps {
    /// Where the file `target` names is saved right now.
    pub(crate) fn save_status(&self, target: &str) -> Result<SaveStatus, String> {
        let (state, computers) = self.look(target.trim())?;
        Ok(SaveStatus {
            target: target.to_string(),
            state,
            computers,
        })
    }

    fn look(&self, t: &str) -> Result<Look, String> {
        if let Some(path) = t.strip_prefix("drive:") {
            return self.look_in_drive(path.trim_matches('/'));
        }
        if let Some(id) = t.strip_prefix("file:") {
            let tid = tree::parse_id(id).ok_or_else(|| format!("{id} is not a tree id"))?;
            let e = tree::entry(&self.a.files, tid).ok_or_else(|| format!("no file {id}"))?;
            plain_file(&self.a.files, &e)?;
            let path = tree::path_of(&self.a.files, tid);
            // Two entries can have one name (made on two computers at
            // once): the path is then the other one's.
            let shown = tree::resolve(&self.a.files, &path).flatten();
            if shown.is_some_and(|s| s.id == tid) {
                return self.look_in_drive(&path);
            }
            return Ok(self.look_at_entry(&e));
        }
        if let Some(h) = t.strip_prefix("content:") {
            let h = h.trim().to_ascii_lowercase();
            if !valid_hash(&h) {
                return Err("content:HASH takes a 64-digit hex hash".into());
            }
            if !self.has_bytes(&h)
                && !self.a.pending.has(&h)
                && space::holders(&self.a.space, &h).is_empty()
            {
                return Err(format!("nothing in the Drive has the content {h}"));
            }
            return Ok(self.look_at_blob(&h));
        }
        if Path::new(t).is_absolute() {
            return self.look_on_disk(Path::new(t));
        }
        if let Some((name, rest)) = t.split_once(':') {
            if let Some(loc) = self.location(name) {
                return self.look_in_location(&loc, rest.trim_matches('/'));
            }
            if rest.starts_with('/')
                && let Some((device, device_name)) = self.device(name)
            {
                return if device == self.a.device_id() {
                    self.look_on_disk(Path::new(rest))
                } else {
                    Ok(only_on(device_name))
                };
            }
        }
        Err(format!(
            "{t}: name a file as drive:PATH, file:ID, LOCATION:PATH, content:HASH or an absolute path here"
        ))
    }

    /// A path in the Drive: the tree's file, or the real one on a disk.
    fn look_in_drive(&self, path: &str) -> Result<Look, String> {
        if path.is_empty() {
            return Err("the Drive's top folder is not a file".into());
        }
        let none = || format!("no {path} in the Drive");
        let entry = tree::resolve(&self.a.files, path).flatten();
        match self.a.spot(path) {
            Some(Spot::Above) => Err(format!("{path} is a folder")),
            Some(Spot::Elsewhere { location, path, .. }) => self.look_in_location(&location, &path),
            Some(Spot::Here {
                adoption,
                path: real,
                root,
                rel,
            }) => {
                // An adopted folder's files stay on their disk.
                if self.a.adoptions().iter().any(|a| a.at == adoption.at) {
                    return if real.is_file() {
                        Ok(self.only_here())
                    } else {
                        Err(none())
                    };
                }
                self.look_in_working_copy(entry, &root.join(rel))
                    .unwrap_or_else(|| Err(none()))
            }
            None => {
                let e = entry.ok_or_else(none)?;
                plain_file(&self.a.files, &e)?;
                Ok(self.look_at_entry(&e))
            }
        }
    }

    /// A file of one of this computer's working copies, `entry` in the
    /// tree (`None`: neither has it). What is on this disk and not in the
    /// Drive yet is on its way: the next sync sends it.
    fn look_in_working_copy(
        &self,
        entry: Option<tree::Entry>,
        file: &Path,
    ) -> Option<Result<Look, String>> {
        if let Some(Err(e)) = entry.as_ref().map(|e| plain_file(&self.a.files, e)) {
            return Some(Err(e));
        }
        let synced = match disk_now(file) {
            // Let go here, or not come down yet: the tree's own.
            None => return entry.map(|e| Ok(self.look_at_entry(&e))),
            Some(_) => self.a.last_synced(file),
        };
        Some(Ok(match (synced, entry) {
            (Some((_, true)), Some(e)) => self.look_at_entry(&e),
            (Some((hash, true)), None) => self.look_at_blob(&hash),
            _ => (self.on_its_way(None), vec![self.this_computer()]),
        }))
    }

    /// A location's file. Another computer's is that computer's own, unless
    /// it is a file of the tree kept there.
    fn look_in_location(&self, loc: &Location, rel: &str) -> Result<Look, String> {
        if !loc.storage.is_empty() {
            return Ok((SaveState::OnDrive { computers: 0 }, Vec::new()));
        }
        if loc.device == self.a.device_id() {
            return self.look_on_disk(&Path::new(&loc.path).join(rel));
        }
        match self.tree_entry_at(&loc.id, rel) {
            Some(e) => {
                plain_file(&self.a.files, &e)?;
                Ok(self.look_at_entry(&e))
            }
            None => Ok(only_on(self.device_name(&loc.device))),
        }
    }

    /// A path on this computer's disks: the Drive's file when it is one.
    fn look_on_disk(&self, file: &Path) -> Result<Look, String> {
        let real = std::fs::canonicalize(file).map_err(|e| format!("{}: {e}", file.display()))?;
        if !real.is_file() {
            return Err(format!("{} is not a file", file.display()));
        }
        match self.drive_path_of(&real) {
            Some(path) => self.look_in_drive(&path),
            None => Ok(self.only_here()),
        }
    }

    /// Where a file on this disk (its real path) shows in the Drive.
    pub(super) fn drive_path_of(&self, real: &Path) -> Option<String> {
        let shown = self.a.in_place();
        self.a
            .my_locations()
            .iter()
            .filter(|l| l.storage.is_empty())
            .find_map(|l| {
                let root = std::fs::canonicalize(&l.path).ok()?;
                let rel = real.strip_prefix(&root).ok()?.to_string_lossy();
                adopt::logical_of(&shown, &l.id, &rel)
            })
    }

    /// A tree file, by the version the tree has.
    fn look_at_entry(&self, e: &tree::Entry) -> Look {
        if e.hash.is_empty() {
            // Made, and its bytes not said yet: whoever made it knows.
            let device = "another computer".into();
            return (SaveState::Waiting { device }, Vec::new());
        }
        self.look_at_blob(&e.hash)
    }

    fn look_at_blob(&self, hash: &str) -> Look {
        let me = self.a.device_id();
        // The queue before the holders: a blob sent meanwhile is said to be
        // on the node before it leaves the queue.
        let item = self.a.pending.get(hash);
        let queued = item.is_some() || self.a.pending.has(hash);
        let holders = space::holders(&self.a.space, hash);
        let mut computers: Vec<String> = space::devices(&self.a.space)
            .into_iter()
            .filter(|d| d.id != me && holders.iter().any(|(who, _)| *who == d.id))
            .map(|d| d.name)
            .collect();
        let elsewhere = computers.first().cloned();
        if self.has_bytes(hash) {
            computers.insert(0, self.this_computer());
        }
        let state = if queued {
            self.on_its_way(item.as_ref())
        } else if holders.is_empty() || holders.iter().any(|(_, how)| how == "stored") {
            SaveState::OnDrive {
                computers: computers.len(),
            }
        } else if let Some(device) = elsewhere {
            SaveState::Waiting { device }
        } else {
            SaveState::Here
        };
        (state, computers)
    }

    /// Whether this computer has a blob's bytes, as a tree file's.
    fn has_bytes(&self, hash: &str) -> bool {
        self.a.is_cached(hash) || self.a.working_file_of(hash).is_some()
    }

    /// The state of bytes that are here and go to the Drive by themselves,
    /// `queued` when they wait in the queue.
    fn on_its_way(&self, queued: Option<&Item>) -> SaveState {
        let signed_out = {
            let cfg = self.a.cfg.lock().expect("cfg");
            crate::session::ended(&cfg, drive_files::now_ms() / 1000)
        };
        let failed = queued.and_then(|i| i.error.as_deref()).map(why_not);
        let why = if signed_out {
            Some(SIGN_IN)
        } else if self.a.drive.is_online() {
            failed
        } else {
            failed.or(Some(UNREACHABLE))
        };
        match why {
            Some(why) => SaveState::NotSent { why: why.into() },
            None => SaveState::Sending,
        }
    }

    fn only_here(&self) -> Look {
        (SaveState::Here, vec![self.this_computer()])
    }

    pub(super) fn this_computer(&self) -> String {
        self.a.cfg.lock().expect("cfg").device_name.clone()
    }
}

fn only_on(device: String) -> Look {
    let computers = vec![device.clone()];
    (SaveState::Waiting { device }, computers)
}

const SIGN_IN: &str = "sign in again";
const UNREACHABLE: &str = "Drive can't be reached";

/// Why a blob did not go, for a person: from what the queue noted of the
/// last try (the node's status, or what went wrong on the way to it).
fn why_not(error: &str) -> &'static str {
    let status = error
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<u16>().ok());
    match status {
        Some(401) => SIGN_IN,
        Some(403) => "this account may not save there",
        Some(413) => "it is too big for Drive",
        Some(507) => "no space left on Drive",
        Some(400..=599) => "Drive did not take it",
        _ if error.contains("missing from this device's cache") => {
            "its bytes are gone from this computer"
        }
        _ => UNREACHABLE,
    }
}

// ── following ───────────────────────────────────────────────────────────

/// The files one connection follows, and what it was told last of each.
#[derive(Default)]
pub(crate) struct Watched(Mutex<Files>);

#[derive(Default)]
struct Files {
    /// By watch id.
    said: HashMap<u64, Followed>,
    /// A task looks at them.
    looking: bool,
}

struct Followed {
    target: String,
    /// `None`: it is not there any more.
    last: Option<SaveStatus>,
}

impl Watched {
    pub(crate) fn end(&self, id: u64) {
        self.0.lock().expect("states").said.remove(&id);
    }

    /// Every file followed; none: whoever looks may stop.
    fn asked(&self) -> Option<Vec<(u64, String)>> {
        let mut files = self.0.lock().expect("states");
        if files.said.is_empty() {
            files.looking = false;
            return None;
        }
        Some(
            files
                .said
                .iter()
                .map(|(id, f)| (*id, f.target.clone()))
                .collect(),
        )
    }

    /// What changed since it was last said, as events.
    fn news(&self, seen: Vec<(u64, Option<SaveStatus>)>) -> Vec<Event> {
        let mut files = self.0.lock().expect("states");
        let mut news = Vec::new();
        for (watch, now) in seen {
            // (Not followed any more.)
            let Some(f) = files.said.get_mut(&watch) else {
                continue;
            };
            if f.last == now {
                continue;
            }
            f.last = now.clone();
            news.push(match now {
                Some(now) => Event::State { watch, now },
                None => Event::Gone {
                    watch,
                    target: f.target.clone(),
                },
            });
        }
        news
    }
}

/// Answer `state`, and with `watch` follow the file from here on.
pub(crate) fn start(c: &Arc<ConnCtx>, id: u64, target: String, watch: bool) {
    let now = match c.apps.save_status(&target) {
        Ok(now) => now,
        Err(e) => return c.answer(id, Err(e)),
    };
    if !watch {
        return c.answer(id, Ok(json(now)));
    }
    // Answered before anyone else can see it is followed: no event of it
    // comes before its answer.
    let mut files = c.states.0.lock().expect("states");
    c.answer(id, Ok(json(&now)));
    let last = Some(now);
    files.said.insert(id, Followed { target, last });
    if !std::mem::replace(&mut files.looking, true) {
        tokio::spawn(follow(Arc::downgrade(c)));
    }
}

/// Look at what a connection follows, and say what changed, until it
/// follows nothing or is gone.
async fn follow(conn: Weak<ConnCtx>) {
    loop {
        tokio::time::sleep(EVERY).await;
        let Some(c) = conn.upgrade() else { return };
        let Some(asked) = c.states.asked() else {
            return;
        };
        let apps = c.apps.clone();
        // Not kept while looking: the connection ends when its app goes.
        drop(c);
        let seen = tokio::task::spawn_blocking(move || {
            asked
                .into_iter()
                .map(|(id, target)| (id, apps.save_status(&target).ok()))
                .collect::<Vec<_>>()
        })
        .await;
        let Ok(seen) = seen else { continue };
        let Some(c) = conn.upgrade() else { return };
        for e in c.states.news(seen) {
            c.event(e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::why_not;

    #[test]
    fn why_a_blob_did_not_go_is_said_plainly() {
        for (error, why) in [
            ("401 Unauthorized", "sign in again"),
            ("403 Forbidden", "this account may not save there"),
            ("413 Payload Too Large", "it is too big for Drive"),
            ("507 Insufficient Storage", "no space left on Drive"),
            ("500 Internal Server Error", "Drive did not take it"),
            ("no answer in 60 s", "Drive can't be reached"),
            (
                "error sending request for url (http://127.0.0.1:1/blobs/ab)",
                "Drive can't be reached",
            ),
            (
                "its bytes are missing from this device's cache",
                "its bytes are gone from this computer",
            ),
        ] {
            assert_eq!(why_not(error), why, "{error}");
        }
    }
}
