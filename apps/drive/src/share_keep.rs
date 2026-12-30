//! What a share link depends on: the files only one computer has ("They
//! download only while it is on."), and a link that keeps its files on the
//! server instead, until it ends.

use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc};
use drive_files::projects::{self as proj, Grant, Level, Part, Share};
use drive_files::{now_ms, space, space_doc};
use loro::LoroDoc;
use serde_json::Value;

use crate::browser::{date, enc, get, human, s};

/// How long a link works, in days (0: until it is taken back).
const ENDS: [(u32, &str); 5] = [
    (0, "No end"),
    (1, "1 day"),
    (7, "7 days"),
    (30, "30 days"),
    (90, "90 days"),
];

const KEEP_TITLE: &str = "Its files stay on the server until the link ends: they download while their computer is off too";

/// How long the next link works, and whether it keeps its files.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Terms {
    days: u32,
    keep: bool,
}

impl Terms {
    /// When a link made at `now` ends (0: never), in ms.
    fn end(self, now: i64) -> i64 {
        match self.days {
            0 => 0,
            days => now + i64::from(days) * 24 * 60 * 60 * 1000,
        }
    }
}

/// Make a link: what it shows is `kinds` (none: every file), `allow` is
/// whether it lets people download and comment.
pub fn make(
    doc: &LoroDoc,
    token: &str,
    project: &str,
    kinds: &[String],
    by: &str,
    allow: (bool, bool),
    terms: Terms,
) -> loro::LoroResult<()> {
    let (download, comments) = allow;
    let grant = Grant {
        level: if comments {
            Level::Comment
        } else {
            Level::View
        },
        person: String::new(),
        expires: terms.end(now_ms()),
        download,
    };
    proj::add_share_grant(doc, token, project, kinds, by, &grant)?;
    proj::set_share_keep(doc, token, terms.keep)
}

/// The files of a project one computer alone has, as the node counts them.
#[derive(Clone, Debug, PartialEq)]
struct OnlyOn {
    /// The computer.
    name: String,
    files: u64,
    bytes: u64,
    online: bool,
    /// Another org's: no link of ours keeps its files.
    lent: bool,
}

fn only_on(answer: &Value) -> Vec<OnlyOn> {
    let one = |v: &Value| OnlyOn {
        name: s(v, "name"),
        files: v["files"].as_u64().unwrap_or(0),
        bytes: v["bytes"].as_u64().unwrap_or(0),
        online: v["online"] == true,
        lent: v["lent"] == true,
    };
    let rows = answer["only_on"].as_array();
    rows.map_or_else(Vec::new, |rows| rows.iter().map(one).collect())
}

/// What is said of them; `keeping`: a link keeps the project's files.
fn said(x: &OnlyOn, keeping: bool) -> String {
    let (name, size) = (&x.name, human(x.bytes));
    let one = x.files == 1;
    let (what, are) = if one {
        (format!("1 file ({size})"), "is")
    } else {
        (format!("{} files ({size})", x.files), "are")
    };
    if keeping && !x.lent {
        return if x.online {
            format!("{what} {are} on the way to the server from {name}.")
        } else {
            let go = if one { "goes" } else { "go" };
            format!("{what} {go} to the server once {name} is on.")
        };
    }
    let they = if one { "It downloads" } else { "They download" };
    format!("{what} {are} only on {name}. {they} only while it is on.")
}

/// Whether a link that works keeps all of a project's files.
fn keeping(reg: &LoroDoc, project: &str, now: i64) -> bool {
    proj::shares(reg, project)
        .iter()
        .any(|x| x.keep && x.kinds.is_empty() && !x.expired(now))
}

/// What the count depends on: the project's parts, each with its
/// location's index and how much of that location is on the node.
fn counted(reg: &LoroDoc, project: &str) -> Vec<(Part, String, usize)> {
    let locations = space::locations(reg);
    let index = |id: &str| {
        let l = locations.iter().find(|l| l.id == id);
        l.map_or_else(String::new, |l| l.index.clone())
    };
    proj::projects(reg)
        .into_iter()
        .filter(|p| p.id == project)
        .flat_map(|p| p.parts)
        .map(|part| {
            let kept = proj::available(reg, &part.location).len();
            (part.clone(), index(&part.location), kept)
        })
        .collect()
}

/// A line for each computer that alone has files of a project.
#[component]
pub fn OnlyOnNotes(space: String, project: String, keeping_now: bool) -> Element {
    let reg = use_doc(space_doc(&space)).loro();
    let now = counted(&reg, &project);
    let kept = keeping_now || keeping(&reg, &project, now_ms());
    let answer = use_resource(use_reactive!(|(space, project, now)| async move {
        let _ = now;
        let (org, id) = (enc(&space), enc(&project));
        get(format!("/only-on?space={org}&project={id}")).await
    }));
    let rows = answer().flatten().map_or_else(Vec::new, |v| only_on(&v));
    let lines: Vec<String> = rows.iter().map(|x| said(x, kept)).collect();
    rsx! {
        for (i , line) in lines.into_iter().enumerate() {
            p { key: "{i}", class: "note", "{line}" }
        }
    }
}

/// The next link's end, and whether it keeps its files.
#[component]
pub fn LinkTerms(terms: Signal<Terms>) -> Element {
    let mut terms = terms;
    let Terms { days, keep } = terms();
    rsx! {
        select {
            title: "When the link stops working",
            onchange: move |e: FormEvent| {
                if let Ok(days) = e.value().parse() {
                    terms.write().days = days;
                }
            },
            for (n , name) in ENDS {
                option { key: "{n}", value: "{n}", selected: n == days, "{name}" }
            }
        }
        label { class: "pin", title: KEEP_TITLE,
            input {
                r#type: "checkbox",
                checked: keep,
                onchange: move |e: FormEvent| terms.write().keep = e.checked(),
            }
            span { "Keep on the server" }
        }
    }
}

/// When a link ends or ended; empty: never.
fn until(link: &Share, now: i64) -> String {
    match link.expires {
        0 => String::new(),
        at if link.expired(now) => format!("ended {}", date(at)),
        at => format!("until {}", date(at)),
    }
}

/// A made link's own box, and its end.
#[component]
pub fn KeepLink(reg: Doc, link: Share) -> Element {
    let now = now_ms();
    let (ended, until) = (link.expired(now), until(&link, now));
    let token = link.token.clone();
    rsx! {
        label { class: "pin", title: KEEP_TITLE,
            input {
                r#type: "checkbox",
                checked: link.keep && !ended,
                disabled: ended,
                onchange: move |e: FormEvent| {
                    let on = e.checked();
                    reg.edit(|d| {
                        let _ = proj::set_share_keep(d, &token, on);
                    });
                },
            }
            span { "Keep on the server" }
            if !until.is_empty() {
                span { class: "s1", "{until}" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINK: &str = "11111111-1111-4111-8111-111111111111";

    fn on(files: u64) -> OnlyOn {
        OnlyOn {
            name: "Voyager".into(),
            files,
            bytes: 2048,
            online: true,
            lent: false,
        }
    }

    #[test]
    fn a_link_ends_when_chosen_and_keeps_its_files_only_when_ticked() {
        let d = LoroDoc::new();
        let p = proj::add_project(&d, "Song A", "MusicRecording").unwrap();
        make(&d, LINK, &p, &[], "t", (true, false), Terms::default()).unwrap();
        let link = proj::share(&d, LINK).unwrap();
        assert!(link.download && !link.comments && !link.keep);
        assert_eq!((link.level, link.expires), (Level::View, 0));
        assert_eq!(until(&link, i64::MAX), "");

        let other = "22222222-2222-4222-8222-222222222222";
        let audio = ["audio".to_string()];
        let week = Terms {
            days: 7,
            keep: true,
        };
        make(&d, other, &p, &audio, "t", (false, true), week).unwrap();
        let link = proj::share(&d, other).unwrap();
        assert!(!link.download && link.comments && link.keep);
        assert_eq!(link.kinds, ["audio"]);
        let left = link.expires - now_ms();
        assert!((6 * 86_400_000..=7 * 86_400_000).contains(&left), "{left}");
        assert!(until(&link, now_ms()).starts_with("until "));
        assert!(until(&link, link.expires).starts_with("ended "));
    }

    #[test]
    fn whoever_makes_a_link_is_told_whose_computer_must_stay_on() {
        let answer = serde_json::json!({ "only_on": [
            { "name": "Voyager", "files": 3, "bytes": 2048, "online": true, "lent": false },
            { "name": "Church PC", "files": 1, "bytes": 10, "online": false, "lent": true },
        ] });
        let rows = only_on(&answer);
        assert_eq!(rows[0], on(3));
        assert_eq!(
            said(&rows[0], false),
            "3 files (2.0 KB) are only on Voyager. They download only while it is on."
        );
        assert_eq!(
            said(&rows[1], false),
            "1 file (10 B) is only on Church PC. It downloads only while it is on."
        );
        // A link keeps the files: ours go to the server, a lender's do not.
        assert_eq!(
            said(&rows[0], true),
            "3 files (2.0 KB) are on the way to the server from Voyager."
        );
        let off = OnlyOn {
            online: false,
            ..on(1)
        };
        assert_eq!(
            said(&off, true),
            "1 file (2.0 KB) goes to the server once Voyager is on."
        );
        assert_eq!(said(&rows[1], true), said(&rows[1], false));
        assert!(only_on(&Value::Null).is_empty());
    }

    #[test]
    fn it_is_counted_again_when_a_file_reaches_the_node() {
        let d = LoroDoc::new();
        let p = proj::add_project(&d, "Song A", "MusicRecording").unwrap();
        proj::add_part(&d, &p, "Mixes", "disk", "Mixes").unwrap();
        let before = counted(&d, &p);
        assert_eq!(before.len(), 1);
        assert_eq!(counted(&d, &p), before);
        let a = proj::Available {
            hash: "h".into(),
            size: 1,
            mtime: 1,
        };
        proj::set_available(&d, "disk", "Mixes/v3.wav", Some(&a)).unwrap();
        assert_ne!(counted(&d, &p), before);

        assert!(!keeping(&d, &p, 0));
        proj::add_share(&d, LINK, &p, &[], "t").unwrap();
        assert!(!keeping(&d, &p, 0));
        proj::set_share_keep(&d, LINK, true).unwrap();
        assert!(keeping(&d, &p, 0));
    }
}
