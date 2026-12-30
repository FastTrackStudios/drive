//! Files a pass would send to a trash and leaves alone, being more than a
//! few at once: a folder that went missing, a copy of the tree that is
//! wrong, or a person who tidied up. That person can say so, or have them
//! put back ([`working::ask`]); an answer is good for one pass.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use drive_files::standing::{self, HeldBack};
use drive_files::tree;
use drive_files::working::{self, Answer, Request, WorkingCopy};
use loro::LoroDoc;

use super::Pass;
use super::plan::{Action, InTree};
use crate::agent::Agent;

const WOULD_TRASH: &str = "would go to a trash in one pass";

/// The files `trash` finds gone, by the side they are gone from.
fn back(trash: &[Action]) -> HeldBack {
    let mut held = HeldBack::default();
    for a in trash {
        match a {
            Action::TrashInTree { rel, .. } => held.on_disk.add(rel),
            Action::TrashOnDisk { rel } => held.in_drive.add(rel),
            _ => {}
        }
    }
    held
}

/// Whether an error of a pass is that files were held back.
pub(super) fn is_refusal(error: &str) -> bool {
    error.contains(WOULD_TRASH)
}

impl Agent {
    /// What this pass may do of `trash`: all of it when that is no more than
    /// `limit` files, or no more than a person saw when they said it may go.
    /// Otherwise nothing, and the pass says what it held back.
    pub(super) async fn let_through(
        &self,
        trash: Vec<Action>,
        limit: usize,
        answer: Option<Request>,
        state_file: &Path,
        p: &mut Pass<'_>,
    ) -> Vec<Action> {
        let allowed = match &answer {
            None => limit,
            Some(r) if r.answer == Answer::Remove => r.files.max(limit),
            // (Not one more goes to a trash instead.)
            Some(r) => r.files,
        };
        if trash.len() > allowed {
            p.done.held_back = back(&trash);
            p.done.errors.push(format!(
                "{} files {WOULD_TRASH} (more than {allowed}): left alone; check the folder and the Drive",
                trash.len()
            ));
            return Vec::new();
        }
        let back_again = answer.is_some_and(|r| r.answer == Answer::PutBack);
        if trash.is_empty() || !back_again {
            return trash;
        }
        // Forgotten first, for good: a file that cannot be put back now is
        // then one the other side does not have yet, never one gone from it.
        for rel in trash.iter().flat_map(Action::paths) {
            p.last.files.remove(rel);
        }
        p.vanished.clear();
        if let Err(e) = self.checkpoint(state_file, p).await {
            p.done.errors.push(e);
            return Vec::new();
        }
        turned_around(trash, p.tree)
    }

    /// Whether a person answered for files held back in a working copy here,
    /// and no pass took it up yet.
    pub(crate) fn has_new_answer(&self) -> bool {
        self.my_working_copies()
            .iter()
            .any(|w| new_answer(self, w, &self.state_file(w)).is_some())
    }
}

/// What is gone on one side comes back from the other.
fn turned_around(trash: Vec<Action>, tree: &BTreeMap<String, InTree>) -> Vec<Action> {
    trash
        .into_iter()
        .filter_map(|a| match a {
            Action::TrashInTree { rel, id } => {
                let hash = tree.get(&rel)?.hash.clone();
                Some(Action::Down { rel, id, hash })
            }
            Action::TrashOnDisk { rel } => Some(Action::Up { rel, id: None }),
            other => Some(other),
        })
        .collect()
}

/// Where the last answer used is noted (its [`Request::at`]).
fn used_file(state_file: &Path) -> PathBuf {
    state_file.with_extension("answered")
}

/// The last answer a pass here used (0: none).
pub(super) fn used(state_file: &Path) -> i64 {
    std::fs::read_to_string(used_file(state_file))
        .ok()
        .and_then(|t| t.trim().parse().ok())
        .unwrap_or(0)
}

fn new_answer(a: &Agent, w: &WorkingCopy, state_file: &Path) -> Option<Request> {
    standing::unanswered(&a.space, w).filter(|r| r.at != used(state_file))
}

/// The answer for this pass, if there is a new one. It is noted as used
/// before anything is done with it, so it never serves a second pass, also
/// when this one is cut short.
pub(super) fn take(a: &Agent, w: &WorkingCopy, state_file: &Path) -> Option<Request> {
    let answer = new_answer(a, w, state_file)?;
    let at = answer.at.to_string();
    if let Err(e) = drive_local::write_private(&used_file(state_file), at.as_bytes()) {
        tracing::warn!(error = %e, "an answer about files held back could not be noted: it is not used");
        return None;
    }
    tracing::info!(
        working.root = %w.root,
        working.answer = ?answer.answer,
        working.files = answer.files,
        "a person answered for files held back"
    );
    Some(answer)
}

/// `drive working --allow-deletes PATH`: the files held back in the working
/// copy at `path` may go to the trash, as many as there are now (returned).
pub(crate) fn allow_deletes(
    registry: &LoroDoc,
    files: &LoroDoc,
    path: &str,
    by: &str,
) -> Result<usize, String> {
    let path = path.trim_start_matches("drive:");
    let root = tree::resolve(files, path)
        .flatten()
        .map(|e| tree::id_string(e.id));
    let w = working::working_copies(registry)
        .into_iter()
        .find(|w| Some(&w.root) == root.as_ref())
        .ok_or_else(|| format!("{path} is no working copy (`drive working` lists them)"))?;
    let held = standing::of(registry, &w).map_or(0, |s| s.held_back.count());
    if held == 0 {
        return Err(format!("nothing is held back in {path}"));
    }
    working::ask(registry, &w, Answer::Remove, held, by).map_err(|e| e.to_string())?;
    Ok(held)
}
