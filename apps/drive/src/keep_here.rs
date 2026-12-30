//! "Keep in Drive…" on a folder of a computer's disk, browsed live
//! (docs/browse.md): the folder is put in the Drive at a path, its files
//! staying where they are, and what is still being sent of it shows here.

use app_shell::gestures::Detent;
use app_shell::ui::Sheet;
use dioxus::prelude::*;
use drive_dioxus::use_doc;
use drive_files::placement::under;
use drive_files::{adopt, files_doc, space, space_doc, tree, working};
use loro::{LoroDoc, LoroValue, ValueOrContainer};
use serde_json::Value;

use crate::browser::{Place, Speaks, human, s, speaking, use_nav};

/// A folder of a disk, as browsing names it.
#[derive(Clone, Debug, PartialEq)]
struct DiskFolder {
    space: String,
    device: String,
    root: String,
    path: String,
}

impl DiskFolder {
    fn name(&self) -> &str {
        self.path.rsplit('/').next().unwrap_or(&self.path)
    }

    fn full(&self) -> String {
        on_disk(&self.root, &self.path)
    }
}

/// `path` in the folder `root` of a disk, without the first `/`.
fn on_disk(root: &str, path: &str) -> String {
    adopt::join(root.trim_matches('/'), path.trim_matches('/'))
}

/// What the registry says of a folder on a disk.
#[derive(Clone, Debug, PartialEq)]
enum InDrive {
    No,
    /// Only shown in the Drive, at this path (`drive adopt`).
    Shown(String),
    /// A working copy of this tree folder, or a folder inside one.
    Kept(String),
}

/// What `reg` says of folder `full` ([`on_disk`]) of `device`.
fn in_drive(reg: &LoroDoc, device: &str, full: &str) -> InDrive {
    let locations = space::locations(reg);
    let folder = |location: &str, sub: &str| {
        let is_it =
            |l: &&space::Location| l.id == location && l.device == device && l.storage.is_empty();
        locations.iter().find(is_it).map(|l| on_disk(&l.path, sub))
    };
    let kept = working::working_copies(reg)
        .into_iter()
        .find(|w| folder(&w.location, &w.sub).is_some_and(|f| under(full, &f)));
    if let Some(w) = kept {
        return InDrive::Kept(w.root);
    }
    adopt::adoptions(reg)
        .into_iter()
        .find(|a| folder(&a.location, &a.sub).is_some_and(|f| f == full))
        .map_or(InDrive::No, |a| InDrive::Shown(a.at))
}

/// What is still to be sent of the working copy of tree folder `root`, as
/// its computer last said (files, bytes). `None`: nothing, or it does not
/// say.
fn sending(reg: &LoroDoc, root: &str) -> Option<(u64, u64)> {
    let ValueOrContainer::Container(copy) = reg.get_map("working").get(root)? else {
        return None;
    };
    let ValueOrContainer::Value(LoroValue::String(status)) = copy.into_map().ok()?.get("status")?
    else {
        return None;
    };
    let status: Value = serde_json::from_str(&status.to_string()).ok()?;
    let left = &status["sending"];
    let files = left["files"].as_u64().filter(|n| *n > 0)?;
    Some((files, left["bytes"].as_u64().unwrap_or(0)))
}

fn sending_said((files, bytes): (u64, u64)) -> String {
    let s = if files == 1 { "" } else { "s" };
    format!("Sending {files} file{s} ({})", human(bytes))
}

/// Why a computer cannot be asked now, if it cannot (`speaks`: what its
/// Drive says it does, `None` while it is off).
fn why_not(name: &str, speaks: Option<&Speaks>) -> Option<String> {
    let Some(speaks) = speaks else {
        return Some(format!("{name} is offline"));
    };
    let can = |all: &Vec<String>| all.iter().any(|c| c == "keep");
    let can = speaks.capabilities.as_ref().is_some_and(can);
    (!can).then(|| format!("Update Drive on {name}"))
}

/// Ask the folder's computer to put it in the Drive at `at`: its path
/// there, or why not.
async fn ask(f: &DiskFolder, at: &str) -> Result<String, String> {
    let body = serde_json::json!({ "root": f.root, "path": f.path, "at": at }).to_string();
    let (status, bytes) = crate::host::request(
        "POST",
        &format!("{}/keep", crate::browse::base(&f.space, &f.device)),
        Some("application/json"),
        Some(body.into_bytes()),
    )
    .await
    .ok_or("The server did not answer")?;
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if (200..300).contains(&status) {
        return Ok(s(&v, "at"));
    }
    Err(match s(&v, "why") {
        why if !why.is_empty() => why,
        _ => format!("The server refused ({status})"),
    })
}

/// The button for a browsed folder; for one that is in the Drive, what is
/// still being sent and the way to it. (Nothing for a whole disk.)
#[component]
pub fn KeepHere(space: String, device: String, root: String, path: String) -> Element {
    let reg = use_doc(space_doc(&space));
    let mut open = use_signal(|| false);
    let mut at = use_signal(String::new);
    // The folder last asked for: on its way until the registry has it.
    let asked = use_signal(|| None::<String>);
    if path.trim_matches('/').is_empty() {
        return rsx! {};
    }
    let folder = DiskFolder {
        space: space.clone(),
        device,
        root,
        path,
    };
    let r = reg.loro();
    let known = in_drive(&r, &folder.device, &folder.full());
    if let InDrive::Kept(root) = known {
        let left = sending(&r, &root);
        return rsx! {
            InTheDrive { space, root, left }
        };
    }
    if asked().is_some_and(|a| a == folder.full()) {
        return rsx! {
            span { class: "count", "Putting it in the Drive…" }
        };
    }
    let name = space::devices(&r)
        .into_iter()
        .find(|d| d.id == folder.device)
        .map_or_else(|| folder.device.clone(), |d| d.name);
    let why = why_not(&name, speaking(&reg).get(&folder.device));
    let suggested = match known {
        InDrive::Shown(there) => there,
        _ => folder.name().to_string(),
    };
    let title = why.clone().unwrap_or_else(|| {
        format!("In the Drive on every computer; its files stay where they are on {name}")
    });
    let heading = format!("Keep {} in Drive", folder.name());
    let render = Callback::new(move |()| {
        let folder = folder.clone();
        rsx! {
            KeepForm { folder, at, open, asked }
        }
    });
    rsx! {
        button {
            class: "primary ghost",
            disabled: why.is_some(),
            title: "{title}",
            onclick: move |_| {
                at.set(suggested.clone());
                open.set(true);
            },
            "Keep in Drive…"
        }
        Sheet {
            open: open(),
            title: heading,
            detent: Detent::Fit,
            detents: vec![Detent::Fit],
            render,
            on_close: move |()| open.set(false),
        }
    }
}

/// Asks where in the Drive, then for the folder to be put there.
#[component]
fn KeepForm(
    folder: DiskFolder,
    at: Signal<String>,
    open: Signal<bool>,
    asked: Signal<Option<String>>,
) -> Element {
    let mut at = at;
    let mut open = open;
    let mut asked = asked;
    let mut busy = use_signal(|| false);
    let mut why = use_signal(String::new);
    let go = use_callback(move |()| {
        if busy() || at().trim().is_empty() {
            return;
        }
        let there = match adopt::logical_path(at().trim()) {
            Ok(there) => there,
            Err(e) => return why.set(e),
        };
        let folder = folder.clone();
        busy.set(true);
        why.set(String::new());
        spawn(async move {
            match ask(&folder, &there).await {
                Ok(_) => {
                    asked.set(Some(folder.full()));
                    open.set(false);
                }
                Err(e) => why.set(e),
            }
            busy.set(false);
        });
    });
    rsx! {
        div { class: "nameform",
            input {
                class: "nameinput",
                "aria-label": "Where in the Drive",
                title: "Where in the Drive",
                placeholder: "Studio/Songs",
                value: "{at}",
                autofocus: true,
                oninput: move |e| at.set(e.value()),
                onkeydown: move |e: KeyboardEvent| {
                    if e.key().to_string() == "Enter" {
                        go.call(());
                    }
                },
            }
            if !why().is_empty() {
                p { class: "note", role: "alert", "{why}" }
            }
            button {
                class: "primary wide",
                disabled: busy() || at().trim().is_empty(),
                onclick: move |_| go.call(()),
                if busy() { "Asking…" } else { "Keep in Drive" }
            }
        }
    }
}

/// A folder that is in the Drive (tree folder `root`): what is `left` to
/// send, and the way to it.
#[component]
fn InTheDrive(space: String, root: String, left: Option<(u64, u64)>) -> Element {
    let nav = use_nav();
    let files = use_doc(files_doc(&space));
    let at = tree::parse_id(&root)
        .map(|id| tree::path_of(&files.loro(), id))
        .unwrap_or_default();
    rsx! {
        if let Some(left) = left {
            span { class: "count", {sending_said(left)} }
        }
        button {
            class: "primary ghost",
            title: "/{at}",
            onclick: move |_| nav.go_home(Place::Drive(Some(root.clone()))),
            "Open in Drive"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A registry with a laptop's location `/mnt/disk/Music`.
    fn registry() -> LoroDoc {
        let reg = LoroDoc::new();
        space::add_location(
            &reg,
            &space::Location {
                id: "loc".into(),
                name: "Music".into(),
                device: "lap".into(),
                path: "/mnt/disk/Music".into(),
                volume: "/mnt/disk".into(),
                storage: String::new(),
                mirror_of: String::new(),
                index: String::new(),
                files: 0,
                bytes: 0,
                built: 0,
            },
        )
        .unwrap();
        reg
    }

    fn keep(reg: &LoroDoc, root: &str, sub: &str) {
        working::bind(
            reg,
            &working::WorkingCopy {
                root: root.into(),
                device: "lap".into(),
                location: "loc".into(),
                sub: sub.into(),
                added: 1,
            },
        )
        .unwrap();
    }

    #[test]
    fn a_folder_in_the_drive_is_known_by_where_it_is_on_disk() {
        let reg = registry();
        let song = on_disk("/mnt/disk", "Music/Song");
        assert_eq!(in_drive(&reg, "lap", &song), InDrive::No);
        adopt::adopt(
            &reg,
            &adopt::Adoption {
                at: "Studio/Song".into(),
                location: "loc".into(),
                sub: "Song".into(),
                by: "lap".into(),
                added: 1,
            },
        )
        .unwrap();
        assert_eq!(
            in_drive(&reg, "lap", &song),
            InDrive::Shown("Studio/Song".into())
        );
        keep(&reg, "1@1", "Song");
        let kept = InDrive::Kept("1@1".into());
        assert_eq!(in_drive(&reg, "lap", &song), kept);
        // Browsed from another root of that computer, or a folder inside.
        assert_eq!(
            in_drive(&reg, "lap", &on_disk("/", "mnt/disk/Music/Song/Takes")),
            kept
        );
        // The folder above, one beside it, and another computer's.
        for (device, path) in [
            ("lap", "Music"),
            ("lap", "Music/Song 2"),
            ("nas", "Music/Song"),
        ] {
            let full = on_disk("/mnt/disk", path);
            assert_eq!(
                in_drive(&reg, device, &full),
                InDrive::No,
                "{device} {path}"
            );
        }
    }

    #[test]
    fn what_is_still_sent_is_said_when_the_computer_says_it() {
        let reg = registry();
        keep(&reg, "1@1", "Song");
        assert_eq!(sending(&reg, "1@1"), None, "it says nothing");
        assert_eq!(sending(&reg, "2@1"), None, "no such working copy");
        let status = |json: &str| {
            let copies = reg.get_map("working");
            let copy = copies.ensure_mergeable_map("1@1").unwrap();
            copy.insert("status", json).unwrap();
            sending(&reg, "1@1")
        };
        let said = status(r#"{"sending":{"files":212,"bytes":40802189312},"more":1}"#).unwrap();
        assert_eq!(sending_said(said), "Sending 212 files (38.0 GB)");
        assert_eq!(status(r#"{"sending":{"files":1}}"#), Some((1, 0)));
        for nothing in [
            r#"{"sending":{"files":0,"bytes":0}}"#,
            r#"{"sending":null}"#,
            "{}",
            "not json",
        ] {
            assert_eq!(status(nothing), None, "{nothing}");
        }
    }

    #[test]
    fn a_computer_that_is_off_or_too_old_is_not_asked() {
        let speaks = |capabilities: Option<&[&str]>| Speaks {
            version: 4,
            build: None,
            capabilities: capabilities.map(|c| c.iter().map(|c| c.to_string()).collect()),
        };
        assert_eq!(
            why_not("Battleship", None).as_deref(),
            Some("Battleship is offline")
        );
        for old in [speaks(None), speaks(Some(&["browse"]))] {
            assert_eq!(
                why_not("Battleship", Some(&old)).as_deref(),
                Some("Update Drive on Battleship")
            );
        }
        let now = speaks(Some(&["browse", "keep"]));
        assert_eq!(why_not("Battleship", Some(&now)), None);
    }
}
