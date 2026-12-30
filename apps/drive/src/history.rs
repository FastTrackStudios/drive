//! History in the app: who changed a note or another document and when,
//! with a way back ([`DocHistory`]), and what others did in a project's
//! folders since you last had it open ([`SinceHere`]).

use std::cell::Cell;
use std::rc::Rc;

use app_shell::ui::{Shell, use_shell};
use dioxus::prelude::*;
use drive_dioxus::history::{HistoryPanel, Restored, person, sleep, when};
use drive_dioxus::{Doc, OrgMember, env, use_doc, use_drive, use_members};
use drive_files::activity::{self, Activity, Did, Touched};
use drive_files::{files_doc, projects, space_doc, tree};
use serde::{Deserialize, Serialize};

use crate::common::{counted, number, undoable};
use crate::nav::{Place, use_nav};

pub const STYLE: Asset = asset!("/assets/history.css");

/// A document's history, folded until somebody wants it: nothing is read
/// before.
#[component]
pub fn DocHistory(id: String) -> Element {
    let mut open = use_signal(|| false);
    rsx! {
        div { class: "hs",
            button {
                class: "hs-head",
                "aria-expanded": if open() { "true" } else { "false" },
                onclick: move |_| open.toggle(),
                "History"
                span { class: "hs-turn", "aria-hidden": "true", "›" }
            }
            if open() {
                Opened { id }
            }
        }
    }
}

#[component]
fn Opened(id: String) -> Element {
    let doc = use_doc(id);
    let shell = use_shell();
    let on_restored = use_callback(move |r: Restored| tell(shell, r));
    rsx! {
        HistoryPanel { doc, on_restored }
    }
}

/// "Back to yesterday 14:10", with an Undo that works when the document is
/// closed meanwhile.
fn tell(shell: Shell, restored: Restored) {
    let Restored { words, undo } = restored;
    undoable(shell, words, move |()| undo());
}

/// Away from a project for longer than this (ms) is having been away.
const AWAY_MS: i64 = 30 * 60 * 1000;

/// While a project is on the screen, that is written down this often.
const BEAT_MS: u32 = 30_000;

/// While files keep coming, the list is read again once they pause.
const SETTLE_MS: u32 = 2_000;

/// What was done in more goes than this is shown when asked for: after a
/// month away it would push the project off the screen.
const GOES: usize = 6;

/// More files than this are counted, not listed.
const NAMES: usize = 100;

/// When this browser had a project on the screen (ms since the epoch).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Visit {
    /// The end of the visit before this one; 0 when there was none.
    before: i64,
    /// The last time it was seen.
    last: i64,
}

/// The visit as of `now`: the same one, or a new one after having been away.
fn arriving(kept: Option<Visit>, now: i64) -> Visit {
    let before = match kept {
        None => 0,
        Some(v) if now - v.last > AWAY_MS => v.last,
        Some(v) => v.before,
    };
    Visit { before, last: now }
}

/// Write down that a project is on the screen; gives when the visit before
/// this one ended.
fn seen(key: &str) -> i64 {
    let kept = env::get(key).and_then(|v| serde_json::from_str(&v).ok());
    let visit = arriving(kept, env::now_ms() as i64);
    if let Ok(v) = serde_json::to_string(&visit) {
        env::set(key, &v);
    }
    visit.before
}

/// Whether the page is behind another tab or window. Never, where there are
/// no pages.
async fn hidden() -> bool {
    document::eval("return document.hidden")
        .join::<bool>()
        .await
        .unwrap_or(false)
}

/// When the visit to a project before this one ended, for as long as it is
/// on the screen. A page left open overnight has been away, too.
fn use_visit(key: String) -> Signal<i64> {
    let mut before = use_signal(|| seen(&key));
    use_future(move || {
        let key = key.clone();
        async move {
            loop {
                sleep(BEAT_MS).await;
                if hidden().await {
                    continue;
                }
                let ended = seen(&key);
                if ended != *before.peek() {
                    before.set(ended);
                }
            }
        }
    });
    before
}

/// What others did in a project's folders since you last had it open.
/// Nothing at all when that is nothing.
#[component]
pub fn SinceHere(space: String, project: String) -> Element {
    rsx! {
        // Another project starts over.
        for (space , project) in [(space, project)] {
            Since { key: "{space}/{project}", space, project }
        }
    }
}

#[component]
fn Since(space: String, project: String) -> Element {
    let ctx = use_drive();
    let reg = use_doc(space_doc(&space));
    let files = use_doc(files_doc(&space));
    let members = use_members(space.clone());
    let before = use_visit(format!("drive.seen.{space}.{project}"));
    let mut open = use_signal(|| None::<(String, i64)>);
    let mut all = use_signal(|| false);
    let looked = use_hook(|| Rc::new(Cell::new(false)));
    let tree_doc = files.clone();
    let happened = use_resource(move || {
        let _ = (reg.rev(), files.rev());
        let since = before();
        // At once until all there is has come, so the page does not move
        // under somebody who began to read.
        let settle = if looked.get() { SETTLE_MS } else { 0 };
        looked.set(reg.synced() && files.synced());
        let (reg, files) = (reg.peek(), files.peek());
        let (space, project) = (space.clone(), project.clone());
        async move {
            // The page comes first.
            sleep(settle).await;
            if since == 0 {
                return Vec::new();
            }
            projects::projects(&reg)
                .iter()
                .find(|p| p.id == project)
                .map(|p| {
                    let folders = activity::folders_of(&reg, &files, &space, p);
                    activity::since(&files, &folders, since)
                })
                .unwrap_or_default()
        }
    });

    let me = if ctx.who.is_empty() {
        ctx.me.peek().name.clone()
    } else {
        ctx.who.clone()
    };
    let known = members.read();
    let known: &[OrgMember] = match known.as_ref() {
        Some(Ok(members)) => members,
        _ => &[],
    };
    let happened = happened.read();
    let others: Vec<&Activity> = happened.iter().flatten().filter(|a| a.who != me).collect();
    if others.is_empty() {
        return rsx! {};
    }
    let rest = if all() {
        0
    } else {
        others.len().saturating_sub(GOES)
    };
    let listed = others.len() - rest;
    rsx! {
        h2 { class: "sec", "Since you were here" }
        div { class: "hs-since",
            for a in others.into_iter().take(listed) {
                {
                    let this = (a.who.clone(), a.from);
                    let shown = open.read().as_ref() == Some(&this);
                    let (who, time, did) = (person(&a.who, &me, known), when(a.to), said(a));
                    rsx! {
                        div { key: "{a.from}-{a.who}",
                            button {
                                class: if shown { "hs-go on" } else { "hs-go" },
                                "aria-expanded": if shown { "true" } else { "false" },
                                onclick: move |_| open.set((!shown).then(|| this.clone())),
                                b { "{who}" }
                                span { class: "hs-when", "{time}" }
                                span { class: "hs-did", "{did}" }
                            }
                            if shown {
                                Names {
                                    doc: tree_doc.clone(),
                                    touched: a.files.iter().take(NAMES).cloned().collect::<Vec<_>>(),
                                    rest: a.files.len().saturating_sub(NAMES),
                                }
                            }
                        }
                    }
                }
            }
            if rest > 0 {
                button { class: "hs-go", onclick: move |_| all.set(true),
                    span { class: "hs-when", "Show {number(rest)} more" }
                }
            }
        }
    }
}

/// "6 files changed, 2 added, 1 folder moved to Trash, 1 conflict".
fn said(a: &Activity) -> String {
    let mut parts: Vec<String> = Vec::new();
    // What they are is said where it is not what the part before said.
    let mut before = "";
    for did in [Did::Changed, Did::Added, Did::Moved, Did::Trashed] {
        for (n, of) in [(a.count(did), "file"), (a.folders(did), "folder")] {
            if n == 0 {
                continue;
            }
            let many = if of == before {
                number(n)
            } else {
                counted(n, of)
            };
            before = of;
            parts.push(format!("{many} {}", word(did)));
        }
    }
    if a.conflicts() > 0 {
        parts.push(counted(a.conflicts(), "conflict"));
    }
    let more = if a.more { "more than " } else { "" };
    format!("{more}{}", parts.join(", "))
}

fn word(did: Did) -> &'static str {
    match did {
        Did::Changed => "changed",
        Did::Added => "added",
        Did::Moved => "moved or renamed",
        Did::Trashed => "moved to Trash",
    }
}

fn what(file: &Touched) -> &'static str {
    if file.is_conflict() {
        "conflict"
    } else {
        word(file.did)
    }
}

/// The files somebody did something to, and how many more there are; one
/// still there opens its folder.
#[component]
fn Names(doc: Doc, touched: Vec<Touched>, rest: usize) -> Element {
    let nav = use_nav();
    rsx! {
        div { class: "hs-names",
            for file in touched {
                if file.did == Did::Trashed {
                    div { class: "hs-name",
                        span { class: "hs-file", "{file.name}" }
                        span { class: "hs-did", "{what(&file)}" }
                    }
                } else {
                    button {
                        class: "hs-name",
                        onclick: {
                            let doc = doc.clone();
                            move |_| {
                                let folder = tree::parent_of(&doc.peek(), file.id);
                                nav.go(Place::Drive(folder.map(tree::id_string)));
                            }
                        },
                        span { class: "hs-file", "{file.name}" }
                        span { class: "hs-did", "{what(&file)}" }
                    }
                }
            }
            if rest > 0 {
                span { class: "hs-rest", "and {number(rest)} more" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_dioxus::loro::TreeID;

    #[test]
    fn a_visit_ends_when_one_stays_away() {
        const MIN: i64 = 60_000;
        let first = arriving(None, 100 * MIN);
        assert_eq!(first.before, 0, "a first visit has nothing before it");
        let still = arriving(Some(first), 101 * MIN);
        assert_eq!((still.before, still.last), (0, 101 * MIN));

        let back = arriving(Some(still), 300 * MIN);
        assert_eq!(back.before, 101 * MIN, "since they were last seen");
        // Loading the page again does not lose the news.
        assert_eq!(arriving(Some(back), 310 * MIN).before, 101 * MIN);
        assert_eq!(arriving(Some(back), 340 * MIN).before, 300 * MIN);
    }

    #[test]
    fn what_was_done_is_counted_in_words() {
        let file = |n: i32, name: &str, did| Touched {
            id: TreeID::new(1, n),
            name: name.into(),
            dir: false,
            did,
        };
        let mut a = Activity {
            who: "Voyager".into(),
            from: 0,
            to: 0,
            files: vec![
                file(1, "kick.wav", Did::Changed),
                file(2, "snare.wav", Did::Changed),
                file(3, "pads.wav", Did::Added),
                file(4, "kick (conflict Studio PC 2026-09-21).wav", Did::Added),
            ],
            more: false,
        };
        assert_eq!(said(&a), "2 files changed, 1 added, 1 conflict");
        a.files.push(Touched {
            dir: true,
            ..file(5, "Old Stems", Did::Trashed)
        });
        a.files.push(file(6, "old mix.wav", Did::Trashed));
        assert_eq!(
            said(&a),
            "2 files changed, 1 added, 1 moved to Trash, 1 folder moved to Trash, 1 conflict"
        );
        a.files.truncate(1);
        assert_eq!(said(&a), "1 file changed");
        a.more = true;
        assert_eq!(said(&a), "more than 1 file changed");
    }
}
