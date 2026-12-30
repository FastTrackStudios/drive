//! Review: how a project's files stand with the people they were sent to:
//! the notes still open, who approved a file and who asked for changes.
//! The node reads it from the files' notes (`GET /review/…`).

use std::cmp::Reverse;

use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc};
use drive_files::links::{Spot, links_doc};
use drive_files::{files_doc, space_doc, tree};
use drive_spine as spine;
use drive_spine::kinds::Kinds;
use serde::Deserialize;
use serde_json::Value;

use crate::browser::{Item, Src, enc, get, hit_item, icon, online, s, tree_item, use_nav};
use crate::links::Clock;

/// What a file's reviewer decided about it as it is now.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Decided {
    guest: bool,
    /// `approved` or `changes`.
    state: String,
    by: String,
    at: i64,
}

/// A file something was said of.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Reviewed {
    #[serde(flatten)]
    at: Spot,
    name: String,
    /// Its notes that are not done yet, of all its notes.
    open: u32,
    notes: u32,
    /// When its last note was written, and by whom.
    last: i64,
    last_by: String,
    review: Option<Decided>,
}

impl Reviewed {
    /// When something was last said of it.
    fn latest(&self) -> i64 {
        self.last.max(self.review.as_ref().map_or(0, |r| r.at))
    }

    /// `3 open`, or how many notes there are once all are done.
    fn count(&self) -> Option<String> {
        match (self.open, self.notes) {
            (0, 0) => None,
            (0, 1) => Some("1 note".into()),
            (0, n) => Some(format!("{n} notes")),
            (n, _) => Some(format!("{n} open")),
        }
    }

    /// `Approved by Dana` or `Dana asked for changes`, and its colour.
    fn verdict(&self) -> Option<(String, &'static str)> {
        let r = self.review.as_ref()?;
        let who = if r.by.is_empty() { "Someone" } else { &r.by };
        let who = if r.guest {
            format!("{who} (guest)")
        } else {
            who.to_owned()
        };
        match r.state.as_str() {
            "approved" => Some((format!("Approved by {who}"), "ok")),
            "changes" => Some((format!("{who} asked for changes"), "warn")),
            _ => None,
        }
    }

    /// The last note: `Dana · today 14:02`.
    fn last_note(&self, clock: Clock) -> String {
        match (self.last, self.last_by.as_str()) {
            (0, _) => String::new(),
            (at, "") => clock.at(at),
            (at, who) => format!("{who} · {}", clock.at(at)),
        }
    }
}

/// The node's answer, what was said last first.
fn read(answer: &Value) -> Result<Vec<Reviewed>, String> {
    let mut files: Vec<Reviewed> =
        serde_json::from_value(answer["files"].clone()).map_err(|e| e.to_string())?;
    files.sort_by_key(|f| Reverse(f.latest()));
    Ok(files)
}

async fn reviewed(space: &str, project: &str) -> Result<Vec<Reviewed>, String> {
    let url = format!("/review/{}/{}", enc(space), enc(project));
    let got = crate::host::request("GET", &url, None, None).await;
    read(&crate::send::answer(got)?)
}

/// What a file is looked up in, to pick it.
#[derive(Clone)]
struct Shelves {
    space: String,
    files: Doc,
    reg: Doc,
    spine: Doc,
}

impl Shelves {
    /// A reviewed file as the browser shows it.
    async fn item(&self, f: &Reviewed) -> Option<Item> {
        let kinds = Kinds::load(&self.spine.peek());
        if f.at.in_tree() {
            let entry = tree::resolve(&self.files.peek(), &f.at.path)??;
            let up = online(&self.reg);
            return Some(tree_item(&entry, &f.at.path, &self.reg.peek(), &up, &kinds));
        }
        let folder = f.at.path.rsplit_once('/').map_or("", |(folder, _)| folder);
        let listed = get(format!(
            "/list?space={}&location={}&path={}",
            enc(&self.space),
            enc(&f.at.location),
            enc(folder)
        ))
        .await;
        let hit = listed
            .as_ref()
            .and_then(|v| v["entries"].as_array())
            .and_then(|all| all.iter().find(|e| s(e, "path") == f.at.path));
        Some(hit.map_or_else(|| unlisted(f, &kinds), |h| hit_item(h, &kinds)))
    }
}

/// A file its folder does not list (an index on its way in): enough to
/// read its notes.
fn unlisted(f: &Reviewed, kinds: &Kinds) -> Item {
    Item {
        name: f.name.clone(),
        dir: false,
        size: 0,
        mtime: 0,
        kind: kinds.of_file(&f.name, false).clone(),
        src: Src::Index {
            location: f.at.location.clone(),
            path: f.at.path.clone(),
            sampled: String::new(),
        },
        at: String::new(),
        online: false,
        copies: 1,
        kept: None,
        available: None,
    }
}

/// A project's files with notes or a verdict; pressed, one is picked and
/// its notes show beside it. Nothing at all while there is none. For the
/// org's own members: they are who its links are listed to.
#[component]
pub fn ReviewList(space: String, project: String) -> Element {
    let mut nav = use_nav();
    let links = use_doc(links_doc(&space));
    let shelves = Shelves {
        files: use_doc(files_doc(&space)),
        reg: use_doc(space_doc(&space)),
        spine: use_doc(spine::SPINE),
        space: space.clone(),
    };
    // Read again when something came of a link, and when another file is
    // picked: its notes may have been answered meanwhile.
    let moved = format!("{:?}", links.loro().oplog_vv());
    let picked = (nav.selected)().map(|i| i.key());
    let listed = use_resource(use_reactive!(
        |(space, project, moved, picked)| async move {
            let _ = (moved, picked);
            reviewed(&space, &project).await
        }
    ));
    let kinds = Kinds::load(&shelves.spine.loro());
    let pick = use_callback(move |f: Reviewed| {
        let shelves = shelves.clone();
        spawn(async move {
            if let Some(item) = shelves.item(&f).await {
                nav.selected.set(Some(item));
                nav.inspector.set(true);
            }
        });
    });
    let (files, failed) = match listed() {
        Some(Ok(files)) => (files, String::new()),
        Some(Err(why)) => (Vec::new(), why),
        None => (Vec::new(), String::new()),
    };
    if files.is_empty() && failed.is_empty() {
        return rsx! {};
    }
    let clock = Clock::here();
    rsx! {
        h2 { class: "sec", "Review" }
        if !failed.is_empty() {
            p { class: "senderr", role: "alert", "{failed}" }
        }
        div { class: "revs",
            for f in files {
                ReviewRow {
                    key: "{f.at.location}/{f.at.path}",
                    picture: icon(&kinds.of_file(&f.name, false).icon),
                    said: f.last_note(clock),
                    file: f.clone(),
                    on_pick: pick,
                }
            }
        }
    }
}

#[component]
fn ReviewRow(
    file: Reviewed,
    picture: String,
    said: String,
    on_pick: Callback<Reviewed>,
) -> Element {
    let (count, verdict) = (file.count(), file.verdict());
    let (name, path) = (file.name.clone(), file.at.path.clone());
    rsx! {
        button { class: "rev", onclick: move |_| on_pick.call(file.clone()),
            img { class: "lnkicon", src: "{picture}", alt: "" }
            span { class: "revname", title: "{path}", "{name}" }
            span { class: "revsaid",
                if let Some(count) = count {
                    span { class: "chip", "{count}" }
                }
                if let Some((words, colour)) = verdict {
                    span { class: "chip {colour}", "{words}" }
                }
                if !said.is_empty() {
                    span { class: "lnkwhen", "{said}" }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_spine::recur;
    use serde_json::json;

    fn clock() -> Clock {
        Clock {
            now: at(15, 0),
            west: |_| 0,
        }
    }

    fn at(hour: i64, minute: i64) -> i64 {
        recur::days("2026-12-29").unwrap() * 86_400_000 + (hour * 60 + minute) * 60_000
    }

    fn answer() -> Value {
        json!({ "files": [
            {
                "location": "desk", "path": "Songs/Mix v1.wav", "name": "Mix v1.wav",
                "notes": 2, "open": 0, "last": at(9, 5), "last_by": "Dana", "review": null,
            },
            {
                "location": "drive", "path": "Mix v2.wav", "name": "Mix v2.wav",
                "notes": 3, "open": 2, "last": at(8, 0), "last_by": "",
                "review": { "state": "approved", "by": "Dana", "guest": true, "at": at(14, 2) },
            },
        ] })
    }

    #[test]
    fn what_was_said_last_comes_first() {
        let files = read(&answer()).unwrap();
        assert_eq!(files[0].at, Spot::tree("Mix v2.wav"));
        assert_eq!(files[1].at.location, "desk");
        assert_eq!(read(&json!({ "files": [] })), Ok(Vec::new()));
        assert!(read(&Value::Null).is_err());
    }

    #[test]
    fn a_row_says_how_a_file_stands() {
        let files = read(&answer()).unwrap();
        assert_eq!(files[0].count().as_deref(), Some("2 open"));
        assert_eq!(
            files[0].verdict(),
            Some(("Approved by Dana (guest)".to_string(), "ok"))
        );
        assert_eq!(files[0].last_note(clock()), "today 08:00");
        assert_eq!(files[1].count().as_deref(), Some("2 notes"));
        assert_eq!(files[1].verdict(), None);
        assert_eq!(files[1].last_note(clock()), "Dana · today 09:05");
    }

    #[test]
    fn asked_for_changes_names_who_asked() {
        let mut f = Reviewed {
            review: Some(Decided {
                guest: false,
                state: "changes".into(),
                by: "Dana".into(),
                at: 1,
            }),
            ..Reviewed::default()
        };
        assert_eq!(
            f.verdict(),
            Some(("Dana asked for changes".to_string(), "warn"))
        );
        assert_eq!(f.count(), None);
        assert_eq!(f.last_note(clock()), "");
        f.review = None;
        assert_eq!(f.verdict(), None);
    }

    #[test]
    fn a_file_its_folder_does_not_list_is_still_picked() {
        let f = read(&answer()).unwrap().remove(1);
        let item = unlisted(&f, &Kinds::from(Vec::new()));
        assert_eq!(item.key(), "idesk/Songs/Mix v1.wav");
        assert_eq!(item.kind.id, "audio");
    }
}
