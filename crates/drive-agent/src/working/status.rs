//! What is said of the working copies: after each pass, and while files are
//! sent ([`drive_files::standing`]). In the registry, for the other devices;
//! and in a file here, for `drive status` while nothing else runs.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};

use drive_files::standing::{self, Around, Sending, Status};
use drive_files::working::{self, WorkingCopy};
use drive_files::{now_ms, space, tree, versions};
use loro::LoroDoc;
use serde::{Deserialize, Serialize};

use super::{Reconciled, held};
use crate::agent::{Agent, Config};
use crate::pending::{Item, Pending};
use crate::{human, out};

/// When this device last looked through its working copies, and when it last
/// saw something change in one (ms; 0: not since it started).
#[derive(Default)]
pub(crate) struct Looked {
    from: AtomicI64,
    changed: AtomicI64,
}

impl Looked {
    /// Something changed in a working copy. `true`: the first since all were
    /// looked through.
    pub(crate) fn note_change(&self) -> bool {
        let first = !self.is_change_waiting();
        self.changed.store(now_ms(), Ordering::Relaxed);
        first
    }

    /// Every working copy was looked through, from `began` on.
    pub(crate) fn done(&self, began: i64) {
        self.from.store(began, Ordering::Relaxed);
    }

    fn is_change_waiting(&self) -> bool {
        let from = self.from.load(Ordering::Relaxed);
        from == 0 || self.changed.load(Ordering::Relaxed) >= from
    }

    /// For the device's presence.
    pub(crate) fn said(&self) -> serde_json::Value {
        serde_json::json!({
            "checked": self.from.load(Ordering::Relaxed),
            "changed": self.is_change_waiting(),
        })
    }
}

/// The last pass over a working copy, as kept on this device.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Report {
    checked_at: i64,
    /// Files there are two versions of.
    conflicts: usize,
    status: Status,
}

fn path(dir: &Path, w: &WorkingCopy) -> PathBuf {
    dir.join(super::STATE_DIR)
        .join(format!("{}.status.json", w.root.replace(['@', '/'], "_")))
}

/// The queued files whose bytes neither the node nor a storage has.
fn unsent(registry: &LoroDoc, items: Vec<Item>) -> Vec<Item> {
    let is_stored = |i: &Item| {
        let holders = space::holders(registry, &i.hash);
        holders.iter().any(|(_, how)| how == "stored")
    };
    items.into_iter().filter(|i| !is_stored(i)).collect()
}

fn is_in(item: &Item, folder: &Path) -> bool {
    let file = item.in_place.as_ref();
    file.is_some_and(|f| f.path.starts_with(folder))
}

/// The `items` waiting to be sent that are `wanted`, together.
fn sending(items: &[Item], wanted: impl Fn(&Item) -> bool) -> Sending {
    let mut s = Sending::default();
    for item in items.iter().filter(|i| wanted(i)) {
        s.files += 1;
        s.bytes = s.bytes.saturating_add(item.size);
        s.failed += usize::from(item.error.is_some());
    }
    s
}

/// What a pass has to say, less what [`Status::held_back`] says already.
fn went_wrong(pass: &Result<Reconciled, String>) -> Option<&str> {
    match pass {
        Err(e) => Some(e),
        Ok(r) => r.errors.iter().find(|e| !held::is_refusal(e)),
    }
    .map(String::as_str)
}

impl Agent {
    /// Whether the node runs on this same computer.
    fn has_own_node(&self) -> bool {
        crate::server::loopback(&self.cfg.lock().expect("cfg").node).is_some()
    }

    /// This device's working copies with their folders, the ones that are
    /// on its disks.
    fn working_folders(&self) -> Vec<(WorkingCopy, PathBuf)> {
        self.my_working_copies()
            .into_iter()
            .filter_map(|w| Some((w.clone(), self.working_folder(&w).ok()?)))
            .collect()
    }

    /// Say what waits to be sent as it is now: between two passes, during a
    /// long one, and outside the working copies. For the daemon, every few
    /// seconds.
    pub(crate) fn say_waiting(&self) {
        let items = unsent(&self.space, self.pending.list());
        let folders = self.working_folders();
        // A pass sends one file after another: that nothing waits between
        // two of them does not mean it is done.
        let in_a_pass = super::RECONCILING.try_lock().is_err();
        let mut news = false;
        for (w, folder) in &folders {
            let now = sending(&items, |i| is_in(i, folder));
            if let Some(said) = standing::of(&self.space, w)
                && !(in_a_pass && now.files == 0)
            {
                let status = Status {
                    at: now_ms(),
                    sending: now,
                    own_node: self.has_own_node(),
                    ..said
                };
                news |= is_said(standing::say(&self.space, w, &status));
            }
        }
        let elsewhere = Status {
            at: now_ms(),
            sending: sending(&items, |i| !folders.iter().any(|(_, f)| is_in(i, f))),
            own_node: self.has_own_node(),
            no_room: self.no_room.load(Ordering::Relaxed),
            ..Status::default()
        };
        news |= is_said(standing::say_queue(
            &self.space,
            &self.device_id(),
            &elsewhere,
        ));
        if news {
            self.commit_space();
        }
    }
}

fn is_said(said: loro::LoroResult<bool>) -> bool {
    said.unwrap_or_else(|e| {
        tracing::warn!(error = %e, "how this device stands could not be said");
        false
    })
}

/// After a pass over `w`: how it stands now.
pub(super) fn record(a: &Agent, w: &WorkingCopy, pass: &Result<Reconciled, String>) {
    let items = unsent(&a.space, a.pending.list());
    let folder = a.working_folder(w).ok();
    let now = |i: &Item| folder.as_ref().is_some_and(|f| is_in(i, f));
    let held_back = pass.as_ref().map(|p| p.held_back.clone());
    let status = Status {
        added: w.added,
        at: now_ms(),
        sending: sending(&items, now),
        held_back: held_back.unwrap_or_default(),
        own_node: a.has_own_node(),
        answered: held::used(&a.state_file(w)),
        ..Status::default()
    }
    .with_error(went_wrong(pass));
    if is_said(standing::say(&a.space, w, &status)) {
        a.commit_space();
    }
    let report = Report {
        checked_at: now_ms(),
        conflicts: tree::parse_id(&w.root)
            .map_or(0, |root| versions::files(&versions::under(&a.files, root))),
        status,
    };
    if let Ok(bytes) = serde_json::to_vec(&report)
        && let Err(e) = drive_local::write_private(&path(&a.dir, w), &bytes)
    {
        tracing::warn!(error = %e, "could not save a working copy report");
    }
}

/// A working copy in one line: as its last pass left it, with what waits to
/// be sent now (a try can land between two passes).
pub(super) fn line(
    dir: &Path,
    w: &WorkingCopy,
    folder: &Path,
    items: &[Item],
    cut_off: bool,
) -> String {
    let last = std::fs::read(path(dir, w))
        .ok()
        .and_then(|b| serde_json::from_slice::<Report>(&b).ok())
        .filter(|r| r.status.added == w.added);
    let Some(last) = last else {
        return format!("{folder:?}  Not checked yet");
    };
    let status = Status {
        sending: sending(items, |i| is_in(i, folder)),
        ..last.status
    };
    let around = Around {
        conflicts: last.conflicts,
        checked: Some(now_ms() - last.checked_at),
        cut_off,
        here: true,
        ..Around::default()
    };
    format!("{folder:?}  {}", standing::line(&status, &around, human))
}

/// `drive status`: a line for each working copy of this device, and one for
/// what waits outside them.
pub(crate) fn print(dir: &Path, cfg: &Config, cut_off: bool) {
    let Ok(registry) = crate::locate::read_copy(dir, &drive_files::space_doc(&cfg.space)) else {
        out("Working copies: local registry unavailable.");
        return;
    };
    let locations = space::locations(&registry);
    let items = unsent(&registry, Pending::new(dir).list());
    let mut folders: Vec<PathBuf> = Vec::new();
    for w in working::working_copies(&registry) {
        if w.device != cfg.device_id || tree::parse_id(&w.root).is_none() {
            continue;
        }
        let Some(l) = locations.iter().find(|l| l.id == w.location) else {
            out(format!("{:?}  Its location is not here", w.sub));
            continue;
        };
        let folder = Path::new(&l.path).join(&w.sub);
        out(line(dir, &w, &folder, &items, cut_off));
        folders.push(folder);
    }
    let others = sending(&items, |i| !folders.iter().any(|f| is_in(i, f)));
    if others.files > 0 {
        let status = Status {
            sending: others,
            ..Status::default()
        };
        let around = Around {
            cut_off,
            here: true,
            ..Around::default()
        };
        let text = standing::line(&status, &around, human);
        out(format!("Other files  {text}"));
    }
}
