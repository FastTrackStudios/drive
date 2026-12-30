//! What only a person can settle, where its folder is shown: files there are
//! two versions of, and files that are gone from one side of a working copy
//! and were held back on the other, being many at once
//! (docs/working-copies.md).

use dioxus::prelude::*;
use drive_dioxus::{Doc, env};
use drive_files::conflicts::{self, Saver};
use drive_files::standing::{self, Missing};
use drive_files::versions::{self, Two};
use drive_files::working::{self, Answer};

use crate::browser::{date, human, online};
use crate::working::OnDisk;

// ── Two versions ────────────────────────────────────────────────────────

/// A way to settle on one.
#[derive(Clone, Copy, PartialEq)]
enum Keep {
    File,
    Copy,
    Both,
}

/// The files there are two versions of: the first few, each with what can
/// be done about it.
#[component]
pub fn Conflicts(files: Doc, reg: Doc, two: Vec<Two>) -> Element {
    const SHOWN: usize = 3;
    let more = two.len().saturating_sub(SHOWN);
    rsx! {
        for t in two.into_iter().take(SHOWN) {
            Conflict { key: "{t.copy.id}", files: files.clone(), reg: reg.clone(), two: t }
        }
        if more > 0 {
            p { class: "status", "+{more} more with two versions" }
        }
    }
}

#[component]
fn Conflict(files: Doc, reg: Doc, two: Two) -> Element {
    let names = conflicts::device_names(&reg.loro());
    let saver = conflicts::saved_by(&files.loro(), two.file.id);
    let words = words(&two, saver.and_then(|id| names.get(&id)));
    // A version still on its way cannot be put in the other's place.
    let ready = !two.file.hash.is_empty() && !two.copy.hash.is_empty();
    let on = |keep: Keep| {
        let (files, reg, two) = (files.clone(), reg.clone(), two.clone());
        move |_: MouseEvent| settle(&files, &reg, &two, keep)
    };
    rsx! {
        div { class: "confirm settle",
            span { class: "what", "{words.what}" }
            button {
                class: "primary ghost small",
                disabled: !ready,
                title: "{version(two.copy.size, two.copy.mtime)} · the other goes to the Trash",
                onclick: on(Keep::Copy),
                "{words.copy}"
            }
            button {
                class: "primary ghost small",
                disabled: !ready,
                title: "{version(two.file.size, two.file.mtime)} · the other goes to the Trash",
                onclick: on(Keep::File),
                "{words.file}"
            }
            button {
                class: "primary ghost small",
                title: "Two files from now on",
                onclick: on(Keep::Both),
                "Keep both"
            }
        }
    }
}

/// `1.2 MB · Dec 29, 2026`.
fn version(size: u64, mtime: i64) -> String {
    format!("{} · {}", human(size), date(mtime))
}

#[derive(Debug, PartialEq)]
struct Words {
    what: String,
    /// The button that keeps the version the file has.
    file: String,
    /// The one that keeps the copy's.
    copy: String,
}

/// `saver`: the name of the device the file's own version is from, where
/// that is known.
fn words(two: &Two, saver: Option<&String>) -> Words {
    let from = &two.said.device;
    let name = if two.at.is_empty() {
        two.file.name.clone()
    } else {
        format!("{}/{}", two.at, two.file.name)
    };
    let (what, file) = match saver.filter(|d| *d != from) {
        Some(d) => (
            format!("{name} was changed on {d} and {from}"),
            format!("Keep {d}'s"),
        ),
        None => (
            format!("{name} has two versions, one from {from}"),
            "Keep the other".to_string(),
        ),
    };
    Words {
        what,
        file,
        copy: format!("Keep {from}'s"),
    }
}

/// In one edit, so nobody sees it half done.
fn settle(files: &Doc, reg: &Doc, two: &Two, keep: Keep) {
    let names = conflicts::device_names(&reg.peek());
    let device = saver_id();
    let by = Saver {
        device: &device,
        names: &names,
    };
    files.edit(|d| {
        let _ = match keep {
            Keep::File => versions::keep_file(d, two.copy.id),
            Keep::Copy => versions::keep_copy(d, two.file.id, two.copy.id, by),
            Keep::Both => versions::keep_both(d, two.copy.id),
        };
    });
}

/// This browser's id in the notes about who saved what: its own for good,
/// not a name anybody sees.
fn saver_id() -> String {
    const KEY: &str = "drive.saver";
    if let Some(id) = env::get(KEY).filter(|id| !id.is_empty()) {
        return id;
    }
    let random = env::random_hex32();
    let id = format!("browser-{}", &random[..random.len().min(16)]);
    env::set(KEY, &id);
    id
}

// ── Held back ───────────────────────────────────────────────────────────

/// The files the last pass over a working copy held back, and the answer
/// its device is to take up.
#[component]
pub fn HeldBack(reg: Doc, on_disk: OnDisk) -> Element {
    let r = reg.loro();
    let by = crate::rules::me();
    let OnDisk { copy, device, .. } = on_disk;
    let held = standing::of(&r, &copy).map(|s| s.held_back);
    let Some(held) = held.filter(|h| h.count() > 0) else {
        return rsx! {};
    };
    let asked = standing::unanswered(&r, &copy).map(|request| request.answer);
    let up = online(&reg).contains(&copy.device);
    let sides = [
        (deleted(&held.on_disk, &device), listed(&held.on_disk)),
        (removed(&held.in_drive, &device), listed(&held.in_drive)),
    ];
    let count = held.count();
    let on = |answer: Answer| {
        let (reg, copy, by) = (reg.clone(), copy.clone(), by.clone());
        move |_: MouseEvent| {
            reg.edit(|d| {
                let _ = working::ask(d, &copy, answer, count, &by);
            });
        }
    };
    rsx! {
        div { class: "confirm settle",
            for (what , names) in sides.into_iter().filter(|(what, _)| !what.is_empty()) {
                div { key: "{what}", class: "what",
                    "{what}"
                    span { class: "names", title: "{names}", "{names}" }
                }
            }
            if let Some(answer) = asked {
                span { "{waiting(answer, &device, up)}" }
            }
            if asked != Some(Answer::PutBack) {
                button {
                    class: "primary ghost small",
                    title: "They come back where they are gone",
                    onclick: on(Answer::PutBack),
                    "Put them back"
                }
            }
            if asked != Some(Answer::Remove) {
                button {
                    class: "primary ghost small",
                    title: "They go to the Trash on the other side too",
                    onclick: on(Answer::Remove),
                    "Remove them"
                }
            }
        }
    }
}

/// What was deleted in the folder on `device`'s disk (empty: nothing).
fn deleted(m: &Missing, device: &str) -> String {
    match m.files {
        0 => String::new(),
        1 => format!("1 file deleted on {device} is still in the Drive"),
        n => format!("{n} files deleted on {device} are still in the Drive"),
    }
}

/// What was removed from the Drive (empty: nothing).
fn removed(m: &Missing, device: &str) -> String {
    match m.files {
        0 => String::new(),
        1 => format!("1 file removed from the Drive is still on {device}"),
        n => format!("{n} files removed from the Drive are still on {device}"),
    }
}

/// `a.wav, b.wav, +32 more`.
fn listed(m: &Missing) -> String {
    let mut names = m.names.join(", ");
    let more = m.files.saturating_sub(m.names.len());
    if more > 0 {
        names.push_str(&format!(", +{more} more"));
    }
    names
}

/// An answer `device` has not taken up yet.
fn waiting(answer: Answer, device: &str, up: bool) -> String {
    let doing = match answer {
        Answer::Remove => "Removing them",
        Answer::PutBack => "Putting them back",
    };
    if up {
        format!("{doing}…")
    } else {
        format!("{doing} when {device} is online")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_files::tree;
    use loro::LoroDoc;

    /// `Demo/mix.rpp` with a version from `device` beside it.
    fn two(device: &str) -> Two {
        let doc = LoroDoc::new();
        let songs = tree::mkdir(&doc, None, "Songs").unwrap();
        let demo = tree::mkdir(&doc, Some(songs), "Demo").unwrap();
        for name in [
            "mix.rpp".to_string(),
            conflicts::copy_name("mix.rpp", device, "2026-12-29"),
        ] {
            tree::create_file(&doc, Some(demo), &name).unwrap();
        }
        versions::under(&doc, songs).remove(0)
    }

    #[test]
    fn two_versions_are_called_after_the_computers_they_are_from() {
        let studio = "Studio PC".to_string();
        let said = words(&two("Laptop"), Some(&studio));
        assert_eq!(
            said.what,
            "Demo/mix.rpp was changed on Studio PC and Laptop"
        );
        assert_eq!(said.file, "Keep Studio PC's");
        assert_eq!(said.copy, "Keep Laptop's");
        // Nobody knows whose the other is, or both are from one computer:
        // the two buttons still differ.
        for saver in [None, Some(&studio)] {
            let said = words(&two("Studio PC"), saver);
            assert_eq!(
                said.what,
                "Demo/mix.rpp has two versions, one from Studio PC"
            );
            assert_eq!(said.file, "Keep the other");
        }
    }

    #[test]
    fn files_held_back_say_from_which_side_they_are_gone() {
        let mut missing = Missing::default();
        assert_eq!(deleted(&missing, "Studio PC"), "");
        missing.add("take 1.wav");
        assert_eq!(
            deleted(&missing, "Studio PC"),
            "1 file deleted on Studio PC is still in the Drive"
        );
        assert_eq!(listed(&missing), "take 1.wav");
        (2..=34).for_each(|i| missing.add(&format!("take {i}.wav")));
        assert_eq!(
            removed(&missing, "Studio PC"),
            "34 files removed from the Drive are still on Studio PC"
        );
        assert_eq!(
            listed(&missing),
            "take 1.wav, take 2.wav, take 3.wav, take 4.wav, take 5.wav, +29 more"
        );
    }

    #[test]
    fn an_answer_for_a_device_that_is_off_says_it_waits_for_it() {
        assert_eq!(waiting(Answer::Remove, "Laptop", true), "Removing them…");
        assert_eq!(
            waiting(Answer::PutBack, "Laptop", false),
            "Putting them back when Laptop is online"
        );
    }
}
