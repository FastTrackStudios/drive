//! A local observation, not a promise of durability. A retry can finish
//! between passes, so read the current upload queue for the CLI.
use super::Reconciled;
use crate::{
    agent::{Agent, Config},
    human, out,
    pending::{Item, Pending},
};
use drive_files::{
    space,
    working::{self, WorkingCopy},
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Default, Serialize, Deserialize)]
struct Sending {
    files: usize,
    bytes: u64,
    failed: usize,
}

fn sending(folder: &Path, items: &[Item]) -> Sending {
    let mut s = Sending::default();
    for item in items {
        if item
            .in_place
            .as_ref()
            .is_some_and(|f| f.path.starts_with(folder))
        {
            s.files += 1;
            s.bytes = s.bytes.saturating_add(item.size);
            s.failed += usize::from(item.error.is_some());
        }
    }
    s
}

#[derive(Serialize, Deserialize)]
struct Report {
    added: i64,
    checked_at: i64,
    sending: Option<Sending>,
    conflicts: Vec<String>,
    held_back: usize,
    error: Option<String>,
}

fn path(dir: &Path, w: &WorkingCopy) -> PathBuf {
    dir.join(super::STATE_DIR)
        .join(format!("{}.status.json", w.root.replace(['@', '/'], "_")))
}

pub(super) fn record(a: &Agent, w: &WorkingCopy, pass: &Result<Reconciled, String>) {
    let done = pass.as_ref().ok();
    let report = Report {
        added: w.added,
        checked_at: drive_files::now_ms(),
        sending: a
            .working_folder(w)
            .ok()
            .map(|folder| sending(&folder, &a.pending.list())),
        conflicts: done.map(|p| p.conflict_paths.clone()).unwrap_or_default(),
        held_back: done.map_or(0, |p| p.held_back),
        error: match pass {
            Err(e) => Some(e.clone()),
            Ok(r) => r.errors.first().cloned(),
        },
    };
    if let Ok(bytes) = serde_json::to_vec(&report)
        && let Err(e) = drive_local::write_private(&path(&a.dir, w), &bytes)
    {
        tracing::warn!(error=%e,"could not save a working copy report");
    }
}

pub(super) fn line(dir: &Path, w: &WorkingCopy, folder: &Path, items: &[Item]) -> String {
    let last = std::fs::read(path(dir, w))
        .ok()
        .and_then(|b| serde_json::from_slice::<Report>(&b).ok())
        .filter(|r| r.added == w.added);
    let mut parts = vec![format!("working {:?}", folder)];
    let s = sending(folder, items);
    if s.files == 0 {
        parts.push("no pending uploads recorded".into());
    } else {
        let plural = if s.files == 1 { "" } else { "s" };
        parts.push(format!(
            "{} pending upload{plural} ({})",
            s.files,
            human(s.bytes)
        ));
        if s.failed > 0 {
            parts.push(format!("{} failed", s.failed));
        }
    }
    if let Some(r) = last {
        let ago = drive_files::now_ms().saturating_sub(r.checked_at).max(0) / 1000;
        parts.push(format!("last pass {ago}s ago"));
        match r.conflicts.len() {
            0 => (),
            1 => parts.push("1 conflict copy".into()),
            n => parts.push(format!("{n} conflict copies")),
        }
        if r.held_back > 0 {
            parts.push(format!("{} held back", r.held_back));
        }
        if r.error.is_some() {
            parts.push("pass failed".into());
        }
    } else {
        parts.push("no pass recorded".into());
    }
    parts.join(" · ")
}

pub(crate) fn print(dir: &Path) {
    let Ok(cfg) = Config::load(dir) else { return };
    let Ok(doc) = crate::locate::read_copy(dir, &drive_files::space_doc(&cfg.space)) else {
        out("Working copies: local registry unavailable.");
        return;
    };
    let locations = space::locations(&doc);
    let pending = Pending::new(dir).list();
    for w in working::working_copies(&doc)
        .into_iter()
        .filter(|w| w.device == cfg.device_id)
    {
        if drive_files::tree::parse_id(&w.root).is_none() {
            continue;
        }
        if let Some(l) = locations.iter().find(|l| l.id == w.location) {
            let folder = Path::new(&l.path).join(&w.sub);
            out(line(dir, &w, &folder, &pending));
        } else {
            out(format!("working {:?} · location unavailable", w.root));
        }
    }
}
