//! The space at a glance (how much, on what, is it safe, what is new) and
//! its protection: whether every file has the copies asked for, and if not
//! which places are short, with their files one press away.

use std::collections::HashMap;
use std::rc::Rc;

use dioxus::prelude::*;
use drive_dioxus::comments::ago;
use drive_dioxus::{Doc, use_doc, use_drive};
use drive_files::space::{self, Location, Policy, SignIn};
use drive_files::{files_doc, space_doc, tree};
use drive_spine as spine;
use drive_spine::kinds::Kinds;
use serde::Deserialize;

use crate::browser::{
    Hit, Item, Items, Place, Src, device_icon, enc, icon, kind_hue, online, plural, sign_in,
    tree_item, use_nav,
};
use crate::common::{Failed, Nothing, Waiting, counted, human, number, undoable};
use crate::files::{last_seen, on_or_seen};
use crate::page::{
    Answer, Head, Meter, NotYet, Tile, UNREACHABLE, node_rev, percent, quoted, use_answer,
    use_connected,
};

// ── what the node answers ───────────────────────────────────────────────

/// `/stats`: files and bytes, by extension, and the latest files (none from
/// a node of before it said them).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Stats {
    files: u64,
    bytes: u64,
    exts: HashMap<String, (u64, u64)>,
    newest: Vec<Hit>,
}

/// Files checked for their copies, and how many have them.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Standing {
    /// The place they are in (empty: all of them).
    location: String,
    files: u64,
    ok: u64,
    bytes: u64,
    bytes_ok: u64,
}

impl Standing {
    fn short(&self) -> u64 {
        self.files.saturating_sub(self.ok)
    }

    fn short_bytes(&self) -> u64 {
        self.bytes.saturating_sub(self.bytes_ok)
    }
}

/// One policy, checked.
#[derive(Clone, Debug, PartialEq, Deserialize)]
struct Report {
    policy: Policy,
    files: u64,
    ok: u64,
    #[serde(default)]
    locations: Vec<Standing>,
}

/// Every file against all the policies at once.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Together {
    files: u64,
    ok: u64,
    bytes: u64,
    bytes_ok: u64,
    locations: Vec<Standing>,
}

/// `/protection`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Checked {
    reports: Vec<Report>,
    all: Option<Together>,
}

impl Checked {
    /// Whether these policies, as they are now, are what was checked.
    fn knows(&self, policies: &[Policy]) -> bool {
        let checked = |p: &Policy| self.reports.iter().any(|r| r.policy == *p);
        policies.iter().all(checked)
    }

    /// How the files stand against everything asked of them. A node of
    /// before it said so (`all`) has only each policy's own count: then a
    /// place stands as the policy that finds the most short there says.
    fn together(&self) -> Together {
        if let Some(all) = &self.all {
            return all.clone();
        }
        let mut places: Vec<Standing> = Vec::new();
        for l in self.reports.iter().flat_map(|r| &r.locations) {
            match places.iter_mut().find(|p| p.location == l.location) {
                Some(p) if p.ok > l.ok => *p = l.clone(),
                Some(_) => {}
                None => places.push(l.clone()),
            }
        }
        let sum = |of: fn(&Standing) -> u64| places.iter().map(of).sum::<u64>();
        Together {
            files: sum(|p| p.files),
            ok: sum(|p| p.ok),
            bytes: sum(|p| p.bytes),
            bytes_ok: sum(|p| p.bytes_ok),
            locations: places,
        }
    }
}

/// `/at-risk`; `total` is missing from a node of before it said it.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Short {
    results: Vec<Hit>,
    total: Option<u64>,
    bytes: u64,
}

/// How many files the list of files at risk asks for: as many as the node
/// gives.
const AT_RISK_LISTED: usize = 1000;

/// How the files stand against what is asked of them now: a check from
/// before a policy was made or changed is no answer, the next one is on its
/// way.
fn use_standing(space: &str, reg: &Doc) -> (Answer<Checked>, Callback<()>) {
    let url = format!("/protection?space={}&limit=0", enc(space));
    let (answer, again) = use_answer::<Checked>(url, node_rev(reg));
    let policies = space::policies(&reg.loro());
    let current = answer.filter(|a| a.as_ref().is_none_or(|c| c.knows(&policies)));
    (current, again)
}

/// The computers' folders that no policy covers: nothing checks whether they
/// have copies. (A folder that is itself a copy needs none.)
fn uncovered(policies: &[Policy], locations: &[Location]) -> Vec<Location> {
    let covers = |p: &Policy, id: &String| p.scope.is_empty() || p.scope.contains(id);
    folders_of(locations)
        .filter(|l| !policies.iter().any(|p| covers(p, &l.id)))
        .cloned()
        .collect()
}

/// The folders of the computers, without those that are copies of one.
fn folders_of(locations: &[Location]) -> impl Iterator<Item = &Location> {
    locations
        .iter()
        .filter(|l| l.storage.is_empty() && l.mirror_of.is_empty())
}

/// How many files a list holds, in words. `total` is how many there are
/// (when known); `cut`: the list ended at its limit.
pub fn how_many(shown: usize, total: Option<usize>, cut: bool) -> String {
    match total {
        Some(total) if total > shown => {
            format!("{} of {}", number(shown as u64), counted(total, "file"))
        }
        None if cut => format!("{}+ files", number(shown as u64)),
        _ => counted(shown, "file"),
    }
}

/// A file of the Drive's own tree, by its path.
type Own = (String, tree::Entry);

/// The Drive's own files, without what is in its Trash; read again only
/// when the tree has changed.
pub fn use_own_files(space: &str) -> Rc<Vec<Own>> {
    let doc = use_doc(files_doc(space));
    let mut last = use_hook(|| CopyValue::new((String::new(), 0u64, Rc::new(Vec::<Own>::new()))));
    let (id, rev) = (doc.id.clone(), doc.rev());
    let same = {
        let l = last.peek();
        l.0 == id && l.1 == rev
    };
    if !same {
        let files = Rc::new(tree::files_under(&doc.loro(), ""));
        last.set((id, rev, files));
    }
    last.peek().2.clone()
}

// ── overview ────────────────────────────────────────────────────────────

/// One kind's share of the files.
#[derive(Clone, Debug, PartialEq)]
struct Share {
    kind: String,
    files: u64,
    bytes: u64,
}

/// The files by their top kinds, the biggest first: those the node counted
/// by extension, and the Drive's own.
fn shares(exts: &HashMap<String, (u64, u64)>, own: &[Own], kinds: &Kinds) -> Vec<Share> {
    let mut out: Vec<Share> = Vec::new();
    let mut add = |name: &str, files: u64, bytes: u64| {
        let k = kinds.of_file(name, false);
        let top = if k.parent.is_empty() || k.parent == "doc" {
            &k.id
        } else {
            &k.parent
        };
        match out.iter_mut().find(|s| s.kind == *top) {
            Some(s) => {
                s.files += files;
                s.bytes += bytes;
            }
            None => out.push(Share {
                kind: top.clone(),
                files,
                bytes,
            }),
        }
    };
    for (ext, (files, bytes)) in exts {
        add(&format!("x.{ext}"), *files, *bytes);
    }
    for (_, e) in own {
        add(&e.name, 1, e.size);
    }
    out.sort_by(|a, b| (b.bytes, b.files, &a.kind).cmp(&(a.bytes, a.files, &b.kind)));
    out
}

#[component]
pub fn Overview(space: String) -> Element {
    let nav = use_nav();
    let reg = use_doc(space_doc(&space));
    let spine_doc = use_doc(spine::SPINE);
    let (stats, again) =
        use_answer::<Stats>(format!("/stats?space={}", enc(&space)), node_rev(&reg));
    let (standing, _) = use_standing(&space, &reg);
    let own = use_own_files(&space);
    let tree_doc = use_doc(files_doc(&space));
    let connected = use_connected();
    let status = (use_drive().status)();
    let r = reg.loro();
    let kinds = Kinds::load(&spine_doc.loro());
    let devices = space::devices(&r);
    let locations = space::locations(&r);
    let volumes = space::volumes(&r);
    let up = online(&reg);
    let live = devices.iter().filter(|d| up.contains(&d.id)).count();
    let Some(answer) = stats else {
        return rsx! {
            div { class: "pg",
                Head { title: "Overview" }
                Waiting { rows: 4 }
            }
        };
    };
    let Some(st) = answer else {
        return rsx! {
            div { class: "pg",
                Head { title: "Overview" }
                Failed { words: UNREACHABLE, on_again: again }
            }
        };
    };
    let files = st.files + own.len() as u64;
    let bytes = st.bytes + own.iter().map(|(_, e)| e.size).sum::<u64>();
    let by_kind = shares(&st.exts, &own, &kinds);
    let latest = latest(&st.newest, &own, &r, &tree_doc.loro(), &up, &kinds);
    let policies = space::policies(&r);
    let asked = !policies.is_empty();
    let safe = if asked || reg.synced() {
        let all = folders_of(&locations).count();
        let covered = all - uncovered(&policies, &locations).len();
        safety(standing.as_ref().map(Option::as_ref), asked, (covered, all))
    } else {
        Safety::checking()
    };
    let computers = if devices.is_empty() {
        "None yet".to_string()
    } else if connected {
        format!("{live} of {} on", devices.len())
    } else {
        number(devices.len() as u64)
    };
    let signed_out: Vec<&str> = devices
        .iter()
        .filter(|d| matches!(sign_in(&reg, status, &up, &d.id), Some(SignIn::Ended(_))))
        .map(|d| d.name.as_str())
        .collect();
    let computers_tone = if signed_out.is_empty() { "" } else { "warn" };
    let computers_under = if !signed_out.is_empty() {
        format!("Signed out: {}", signed_out.join(", "))
    } else if devices.len() == 1 {
        "Computer".to_string()
    } else {
        "Computers".to_string()
    };
    rsx! {
        div { class: "pg",
            Head { title: "Overview" }
            div { class: "pgtiles three",
                Tile {
                    picture: "Drive",
                    says: human(bytes),
                    under: counted(files as usize, "file"),
                    onpress: move |()| nav.go(Place::Drive(None)),
                }
                Tile {
                    picture: "Devices",
                    says: computers,
                    under: computers_under,
                    tone: computers_tone,
                    waiting: devices.is_empty() && !reg.synced(),
                    onpress: move |()| nav.go(Place::Devices),
                }
                Tile {
                    picture: "Lock",
                    says: safe.says,
                    under: safe.under,
                    tone: safe.tone,
                    waiting: safe.waiting,
                    onpress: move |()| nav.go(Place::Protection),
                }
            }
            if !latest.is_empty() {
                h2 { "New" }
                div { class: "pgrows",
                    for (item , folder) in latest {
                        NewFile { key: "{item.key()}", item, folder }
                    }
                }
            }
            if !by_kind.is_empty() {
                h2 { "Kinds" }
                div { class: "pgbar", "aria-hidden": "true",
                    for s in by_kind.iter() {
                        div {
                            key: "{s.kind}",
                            style: format!("flex-grow: {}; background: oklch(.68 .14 {})", s.bytes.max(1), kind_hue(&s.kind)),
                        }
                    }
                }
                div { class: "pgtiles two",
                    for s in by_kind.iter() {
                        {
                            let kind = kinds.get(&s.kind).clone();
                            // Files of no kind have no page: their folders do.
                            let place = if kinds.extensions_of(&s.kind).is_empty() {
                                Place::Devices
                            } else {
                                Place::Kind(s.kind.clone())
                            };
                            rsx! {
                                Tile {
                                    key: "{s.kind}",
                                    picture: kind.icon.clone(),
                                    says: plural(&kind.name),
                                    under: format!("{} · {}", counted(s.files as usize, "file"), human(s.bytes)),
                                    hue: kind_hue(&s.kind),
                                    onpress: move |()| nav.go(place.clone()),
                                }
                            }
                        }
                    }
                }
            }
            if !devices.is_empty() {
                h2 { "Computers" }
                div { class: "pgtiles",
                    for d in devices.iter() {
                        {
                            let own: Vec<&Location> = locations.iter().filter(|l| l.device == d.id && l.storage.is_empty()).collect();
                            let bytes: u64 = own.iter().map(|l| l.bytes.max(0) as u64).sum();
                            let place = own.first().map_or(Place::Devices, |l| Place::Location { loc: l.id.clone(), path: String::new() });
                            let holds = if own.is_empty() { "No folders".to_string() } else { human(bytes) };
                            let under = if connected {
                                let seen = last_seen(&d.id, &volumes, &locations);
                                format!("{} · {holds}", on_or_seen(up.contains(&d.id), seen))
                            } else {
                                holds
                            };
                            rsx! {
                                Tile {
                                    key: "{d.id}",
                                    picture: device_icon(d),
                                    says: d.name.clone(),
                                    under,
                                    onpress: move |()| nav.go(place.clone()),
                                }
                            }
                        }
                    }
                }
            }
            Previews {}
        }
    }
}

/// What Overview says of the files' protection.
#[derive(Debug, Default, PartialEq)]
struct Safety {
    says: String,
    under: String,
    tone: &'static str,
    waiting: bool,
}

impl Safety {
    fn checking() -> Safety {
        Safety {
            under: "Checking copies".to_string(),
            waiting: true,
            ..Safety::default()
        }
    }
}

/// `answer`: `None` while the files are checked, `Some(None)` when the node
/// did not say; `asked`: whether anything is asked of them at all;
/// `covered`: of how many of the folders, and how many there are. Safe is
/// only said when every file was counted and has its copies.
fn safety(
    answer: Option<Option<&Checked>>,
    asked: bool,
    (covered, folders): (usize, usize),
) -> Safety {
    let say = |says: &str, under: &str, tone| Safety {
        says: says.to_string(),
        under: under.to_string(),
        tone,
        waiting: false,
    };
    if !asked {
        return say("Not set up", "Protection", "");
    }
    let all = match answer {
        None => return Safety::checking(),
        Some(None) => return say("Not known", "Protection", ""),
        Some(Some(checked)) => checked.together(),
    };
    match (all.files, all.short()) {
        (0, _) => say("No files yet", "Protection", ""),
        (_, 0) if covered < folders => {
            say("Safe", &format!("{covered} of {folders} folders"), "good")
        }
        (_, 0) => say("Safe", "All folders copied", "good"),
        (_, 1) => say("1 file", "needs more copies", "warn"),
        (_, n) => say(&format!("{} files", number(n)), "need more copies", "warn"),
    }
}

impl Together {
    fn short(&self) -> u64 {
        self.files.saturating_sub(self.ok)
    }
}

/// How many of the latest files Overview shows.
const NEW: usize = 5;

/// The latest files of the computers' folders and of the Drive itself, each
/// with the folder it is in.
fn latest(
    found: &[Hit],
    own: &[Own],
    reg: &loro::LoroDoc,
    files: &loro::LoroDoc,
    up: &[String],
    kinds: &Kinds,
) -> Vec<(Item, Place)> {
    let mut newest: Vec<&Own> = own.iter().collect();
    newest.sort_by_key(|(_, e)| std::cmp::Reverse(e.mtime));
    let of_drive = newest.into_iter().take(NEW).map(|(path, e)| {
        let folder = tree::parent_of(files, e.id).map(tree::id_string);
        (tree_item(e, path, reg, up, kinds), Place::Drive(folder))
    });
    let of_places = found.iter().filter_map(|h| {
        let item = h.item(kinds);
        let Src::Index { location, path, .. } = &item.src else {
            return None;
        };
        let folder = Place::Location {
            loc: location.clone(),
            path: path.rsplit_once('/').map_or("", |(p, _)| p).to_string(),
        };
        Some((item, folder))
    });
    let mut out: Vec<(Item, Place)> = of_drive
        .chain(of_places)
        .filter(|(i, _)| i.mtime > 0)
        .collect();
    out.sort_by_key(|(i, _)| std::cmp::Reverse(i.mtime));
    out.truncate(NEW);
    out
}

/// One new file: a press opens its folder with it picked.
#[component]
fn NewFile(item: Item, folder: Place) -> Element {
    let mut nav = use_nav();
    let when = ago(item.mtime);
    let picked = item.clone();
    rsx! {
        button {
            class: "pgnew",
            onclick: move |_| {
                nav.go(folder.clone());
                nav.selected.set(Some(picked.clone()));
            },
            img { src: icon(&item.kind.icon), alt: "", draggable: false }
            span { class: "pgsays",
                b { title: "{item.name}", "{item.name}" }
                span { class: "pgunder", title: "{item.at}", "{crate::results::place_line(&item)}" }
            }
            span { class: "pgwhen", "{when}" }
        }
    }
}

/// `/sidecars/stats`.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct Made {
    count: u64,
    bytes: u64,
    kinds: HashMap<String, MadeKind>,
}

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
struct MadeKind {
    count: u64,
}

impl Made {
    /// `526 thumbnails, 13 waveforms`: a picture in two sizes is one.
    fn words(&self) -> String {
        let of = |k: &str| self.kinds.get(k).map_or(0, |k| k.count) as usize;
        let pictures = of("thumb-256").max(of("thumb-1024"));
        let mut parts = Vec::new();
        if pictures > 0 {
            parts.push(counted(pictures, "thumbnail"));
        }
        if of("peaks") > 0 {
            parts.push(counted(of("peaks"), "waveform"));
        }
        parts.push(human(self.bytes));
        parts.join(" · ")
    }
}

/// The room the thumbnails and waveforms take, and a way to have it back.
/// Not there while there are none, or while the node has not said.
#[component]
fn Previews() -> Element {
    let shell = app_shell::ui::use_shell();
    let mut busy = use_signal(|| false);
    let (made, again) = use_answer::<Made>("/sidecars/stats".to_string(), 0);
    let Some(st) = made.flatten().filter(|m| m.count > 0) else {
        return rsx! {};
    };
    let freed = human(st.bytes);
    let clear = move |_| {
        let freed = freed.clone();
        busy.set(true);
        spawn(async move {
            let body = br#"{"all":true}"#.to_vec();
            let answer = crate::host::request(
                "POST",
                "/sidecars/purge",
                Some("application/json"),
                Some(body),
            )
            .await;
            let done = answer.is_some_and(|(status, _)| (200..300).contains(&status));
            busy.set(false);
            if done {
                shell.toast(format!("{freed} cleared"));
                again.call(());
            } else {
                shell.toast("Could not clear the previews");
            }
        });
    };
    rsx! {
        h2 { "Previews" }
        div { class: "pgrows",
            div { class: "pgrow",
                img { src: icon("Image"), alt: "", draggable: false }
                div { class: "pgsays",
                    b { "Thumbnails and waveforms" }
                    span { class: "pgunder", "{st.words()}" }
                }
                button { class: "primary ghost", disabled: busy(), onclick: clear,
                    if busy() { "Clearing…" } else { "Clear" }
                }
            }
        }
    }
}

// ── protection ──────────────────────────────────────────────────────────

/// A place by its name and whose it is: the computer it is on, or the
/// storage it is a copy in.
#[derive(Clone, Debug, Default, PartialEq)]
struct Named {
    name: String,
    of: String,
    picture: &'static str,
}

fn named(r: &loro::LoroDoc, locations: &[Location], id: &str) -> Named {
    let Some(l) = locations.iter().find(|l| l.id == id) else {
        return Named {
            name: "A folder no longer here".to_string(),
            picture: "Folder",
            ..Named::default()
        };
    };
    if !l.storage.is_empty() {
        let storage = space::storages(r).into_iter().find(|s| s.id == l.storage);
        return Named {
            name: l.name.clone(),
            of: storage.map(|s| s.name).unwrap_or_default(),
            picture: "Storage",
        };
    }
    let device = space::devices(r).into_iter().find(|d| d.id == l.device);
    Named {
        name: l.name.clone(),
        picture: device.as_ref().map_or("PC", device_icon),
        of: device.map(|d| d.name).unwrap_or_default(),
    }
}

/// What to run on a place's computer to copy it into a storage that same
/// computer runs, if it runs one.
fn backup_command(r: &loro::LoroDoc, locations: &[Location], id: &str) -> Option<String> {
    let l = locations
        .iter()
        .find(|l| l.id == id && l.storage.is_empty())?;
    let to = space::storages(r)
        .into_iter()
        .find(|s| s.device == l.device)?;
    Some(format!(
        "drive backup {} {}",
        quoted(&l.name),
        quoted(&to.name)
    ))
}

/// `3 copies · on 2 disks · 1 in another place`.
fn asks(p: &Policy) -> String {
    let count = |n: i64, one: &str, many: &str| {
        let n = n.max(0) as u64;
        format!("{} {}", number(n), if n == 1 { one } else { many })
    };
    let mut parts = vec![count(p.copies, "copy", "copies")];
    if p.media > 1 {
        parts.push(format!("on {}", count(p.media, "disk", "disks")));
    }
    if p.offsite > 0 {
        parts.push(format!("{} in another place", number(p.offsite as u64)));
    }
    parts.join(" · ")
}

#[component]
pub fn Protection(space: String) -> Element {
    let nav = use_nav();
    let shell = app_shell::ui::use_shell();
    let reg = use_doc(space_doc(&space));
    let (standing, again) = use_standing(&space, &reg);
    let r = reg.loro();
    let locations = space::locations(&r);
    let policies = space::policies(&r);
    if policies.is_empty() {
        return rsx! {
            div { class: "pg",
                Head { title: "Protection" }
                if reg.synced() {
                    Unprotected { reg: reg.clone() }
                } else {
                    NotYet { doc: reg.clone() }
                }
            }
        };
    }
    let asking = standing.is_none();
    let Some(checked) = standing.flatten() else {
        return rsx! {
            div { class: "pg",
                Head { title: "Protection" }
                if asking {
                    Waiting { rows: 4 }
                } else {
                    Failed { words: UNREACHABLE, on_again: again }
                }
            }
        };
    };
    let all = checked.together();
    let (mut short, safe): (Vec<Standing>, Vec<Standing>) =
        all.locations.iter().cloned().partition(|l| l.short() > 0);
    short.sort_by_key(|l| std::cmp::Reverse((l.short_bytes(), l.short())));
    let missing = all.short();
    let uncovered = uncovered(&policies, &locations);
    let folders = folders_of(&locations).count();
    let (verdict, tone) = match (all.files, missing) {
        (0, _) => ("No files to protect yet".to_string(), ""),
        (_, 0) if !uncovered.is_empty() => (
            format!(
                "{} of {folders} folders have their copies",
                folders - uncovered.len()
            ),
            "",
        ),
        (_, 0) => ("Every folder has its copies".to_string(), "good"),
        (_, 1) => ("1 file needs more copies".to_string(), "warn"),
        (_, n) => (format!("{} files need more copies", number(n)), "warn"),
    };
    let size = human(all.bytes.saturating_sub(all.bytes_ok));
    let under = if missing > 0 {
        format!("{size} of {}", human(all.bytes))
    } else {
        format!(
            "{} · {}",
            counted(all.files as usize, "file"),
            human(all.bytes)
        )
    };
    rsx! {
        div { class: "pg",
            Head { title: "Protection" }
            div { class: "pgstands",
                img { src: icon("Lock"), alt: "", draggable: false }
                div { class: "pgsays",
                    b { class: "{tone}", "{verdict}" }
                    span { class: "pgunder", "{under}" }
                }
                if missing > 0 {
                    button { class: "primary", onclick: move |_| nav.go(Place::AtRisk(String::new())), "Show files" }
                }
            }
            if !short.is_empty() {
                h2 { "Missing copies" }
                div { class: "pgrows",
                    for l in short {
                        {
                            let command = backup_command(&r, &locations, &l.location);
                            let place = named(&r, &locations, &l.location);
                            let on = place.of.clone();
                            rsx! {
                                div { key: "{l.location}", class: "pgline",
                                    PlaceStands { place, at: l }
                                    if let Some(command) = command {
                                        button {
                                            class: "primary ghost",
                                            onclick: move |_| {
                                                shell.toast(if crate::host::copy_text(&command) {
                                                    format!("Copied: run it on {on}")
                                                } else {
                                                    "Could not copy".to_string()
                                                });
                                            },
                                            "Copy backup command"
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !uncovered.is_empty() {
                h2 { "Not protected" }
                div { class: "pgrows",
                    for l in uncovered {
                        NoCopies { key: "{l.id}", place: named(&r, &locations, &l.id), id: l.id.clone() }
                    }
                }
            }
            if !safe.is_empty() {
                h2 { "Safe" }
                div { class: "pgrows",
                    for l in safe {
                        PlaceStands { key: "{l.location}", place: named(&r, &locations, &l.location), at: l }
                    }
                }
            }
            h2 { "Wanted" }
            div { class: "pgrows",
                for rep in checked.reports {
                    PolicyRow {
                        key: "{rep.policy.id}",
                        places: rep.policy.scope.iter().map(|id| named(&r, &locations, id).name).collect::<Vec<_>>(),
                        report: rep,
                    }
                }
            }
        }
    }
}

/// Nothing is asked of the files yet: one press asks for the usual, and can
/// be taken back.
#[component]
fn Unprotected(reg: Doc) -> Element {
    let shell = app_shell::ui::use_shell();
    let ask = move |_| {
        let policy = Policy {
            id: space::new_id(),
            name: "3-2-1".to_string(),
            scope: Vec::new(),
            copies: 3,
            media: 2,
            offsite: 1,
        };
        if reg.edit(|d| space::set_policy(d, &policy)).is_err() {
            shell.toast("Could not set it up");
            return;
        }
        let reg = reg.clone();
        undoable(shell, "Every file should have 3 copies", move |()| {
            reg.edit(|d| space::remove_policy(d, &policy.id).ok());
        });
    };
    rsx! {
        Nothing { icon: "Lock", words: "No protection yet",
            button { class: "primary", onclick: ask, "Ask for 3 copies of every file" }
        }
    }
}

/// A place and how many of its files have their copies: a press shows the
/// ones that have not, or the place itself when none is short.
#[component]
fn PlaceStands(place: Named, at: Standing) -> Element {
    let nav = use_nav();
    let short = at.short();
    let words = if short == 0 {
        counted(at.files as usize, "file")
    } else {
        format!(
            "{} of {}",
            number(short),
            counted(at.files as usize, "file")
        )
    };
    let to = if short == 0 {
        Place::Location {
            loc: at.location.clone(),
            path: String::new(),
        }
    } else {
        Place::AtRisk(at.location.clone())
    };
    let done = percent(at.ok, at.files);
    let label = format!("{done}% have their copies");
    let tone = if short == 0 { "good" } else { "warn" };
    rsx! {
        button { class: "pgplace", onclick: move |_| nav.go(to.clone()),
            img { src: icon(place.picture), alt: "", draggable: false }
            span { class: "pgsays",
                b { title: "{place.name}", "{place.name}" }
                if !place.of.is_empty() {
                    span { class: "pgunder", "{place.of}" }
                }
            }
            Meter { percent: done, label, tone }
            span { class: "pgshort", "{words}" }
        }
    }
}

/// A folder nothing is asked of: a press opens it.
#[component]
fn NoCopies(place: Named, id: String) -> Element {
    let nav = use_nav();
    let to = Place::Location {
        loc: id,
        path: String::new(),
    };
    rsx! {
        button { class: "pgnew", onclick: move |_| nav.go(to.clone()),
            img { src: icon(place.picture), alt: "", draggable: false }
            span { class: "pgsays",
                b { title: "{place.name}", "{place.name}" }
                if !place.of.is_empty() {
                    span { class: "pgunder", "{place.of}" }
                }
            }
        }
    }
}

/// One thing asked of the files: how many copies, of what, and how it
/// stands. `places` empty: of everything.
#[component]
fn PolicyRow(report: Report, places: Vec<String>) -> Element {
    let nav = use_nav();
    let p = &report.policy;
    let done = report.ok >= report.files;
    let of = if places.is_empty() {
        "Everything".to_string()
    } else {
        places.join(", ")
    };
    let stands = if report.files == 0 {
        "No files yet".to_string()
    } else if done {
        "All have them".to_string()
    } else {
        format!(
            "{} of {}",
            number(report.ok),
            counted(report.files as usize, "file")
        )
    };
    let to = if done {
        None
    } else {
        Some(Place::AtRisk(p.id.clone()))
    };
    rsx! {
        div { class: "pgrow",
            div { class: "pgsays",
                b { title: "{p.name}", "{p.name}" }
                span { class: "pgunder", title: "{of}", "{asks(p)} · {of}" }
            }
            span { class: "pgwhen", "{stands}" }
            if let Some(to) = to {
                button { class: "primary ghost", onclick: move |_| nav.go(to.clone()), "Show files" }
            }
        }
    }
}

/// The files short of copies, in the browser: a place's, a policy's (`of`
/// is the one's or the other's id), or all of them (`of` empty).
#[component]
pub fn AtRisk(space: String, policy: String) -> Element {
    let of = policy;
    let spine_doc = use_doc(spine::SPINE);
    let reg = use_doc(space_doc(&space));
    let r = reg.loro();
    let locations = space::locations(&r);
    let place = locations.iter().any(|l| l.id == of);
    let policies = space::policies(&r);
    // Of files nothing is asked of, none is short: that is no good news.
    let asked = !policies.is_empty()
        && (!place || uncovered(&policies, &locations).iter().all(|l| l.id != of));
    let policy = policies.into_iter().find(|p| p.id == of);
    // Whose files these are: until that is known, "every file has its
    // copies" would be said of nothing.
    let known = of.is_empty() || place || policy.is_some();
    let title = if place {
        let n = named(&r, &locations, &of);
        if n.of.is_empty() {
            n.name
        } else {
            format!("{} on {}", n.name, n.of)
        }
    } else {
        policy.map_or("Files at risk".to_string(), |p| p.name)
    };
    let by = if place { "location" } else { "policy" };
    let (answer, again) = use_answer::<Short>(
        format!(
            "/at-risk?space={}&{by}={}&limit={AT_RISK_LISTED}",
            enc(&space),
            enc(&of)
        ),
        node_rev(&reg),
    );
    let kinds = Kinds::load(&spine_doc.loro());
    let loading = answer.is_none() || (!(known && asked) && !reg.synced());
    let failed = matches!(answer, Some(None));
    let short = answer.flatten().unwrap_or_default();
    let cut = short.results.len() >= AT_RISK_LISTED;
    let items: Vec<Item> = short
        .results
        .iter()
        .map(|h| h.item(&kinds))
        // A node of before it knew places answers with every place's.
        .filter(|i| !place || matches!(&i.src, Src::Index { location, .. } if *location == of))
        .collect();
    let note = if loading || failed || items.is_empty() {
        String::new()
    } else {
        let total = short.total.map(|n| n as usize);
        let many = how_many(items.len(), total, cut);
        if short.bytes > 0 {
            format!("{many} · {}", human(short.bytes))
        } else {
            many
        }
    };
    rsx! {
        div { class: "pg over",
            Head { title, note, keep: true }
            if loading && items.is_empty() {
                Waiting { rows: 8 }
            }
        }
        if failed {
            Failed { words: UNREACHABLE, on_again: again }
        } else if !loading && !known {
            Nothing { icon: "Lock", words: "This is no longer here" }
        } else if !loading && !asked {
            Nothing { icon: "Lock", words: "No protection yet" }
        } else if !loading && items.is_empty() {
            Nothing { icon: "Lock", words: "Every file here has its copies" }
        } else if !items.is_empty() {
            Items { items, show_at: true, empty: String::new(), loading }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(location: &str, files: u64, ok: u64) -> Standing {
        Standing {
            location: location.into(),
            files,
            ok,
            bytes: files * 10,
            bytes_ok: ok * 10,
        }
    }

    fn report(name: &str, locations: Vec<Standing>) -> Report {
        Report {
            policy: Policy {
                id: name.into(),
                name: name.into(),
                scope: Vec::new(),
                copies: 3,
                media: 2,
                offsite: 1,
            },
            files: locations.iter().map(|l| l.files).sum(),
            ok: locations.iter().map(|l| l.ok).sum(),
            locations,
        }
    }

    #[test]
    fn a_file_two_policies_find_short_counts_once() {
        let checked = Checked {
            reports: vec![
                report("two", vec![at("a", 10, 8), at("b", 4, 4)]),
                report("three", vec![at("a", 10, 3)]),
            ],
            all: None,
        };
        let all = checked.together();
        assert_eq!((all.files, all.ok, all.short()), (14, 7, 7));
        assert_eq!((all.bytes, all.bytes_ok), (140, 70));
        // The node's own word goes first.
        let said = Checked {
            all: Some(Together {
                files: 14,
                ok: 6,
                ..Together::default()
            }),
            ..checked
        };
        assert_eq!(said.together().short(), 8);
    }

    #[test]
    fn a_check_from_before_a_policy_was_made_or_changed_is_no_answer() {
        let checked = Checked {
            reports: vec![report("two", vec![at("a", 5, 5)])],
            all: None,
        };
        let two = checked.reports[0].policy.clone();
        let changed = Policy {
            copies: two.copies + 1,
            ..two.clone()
        };
        let made = Policy {
            id: "new".into(),
            ..two.clone()
        };
        assert!(checked.knows(std::slice::from_ref(&two)));
        assert!(!checked.knows(&[changed]));
        assert!(!checked.knows(&[two, made]));
    }

    #[test]
    fn folders_nothing_is_asked_of_are_not_safe() {
        let folder = |id: &str, storage: &str, mirror_of: &str| Location {
            id: id.into(),
            name: id.into(),
            device: "pc".into(),
            path: String::new(),
            volume: String::new(),
            storage: storage.into(),
            mirror_of: mirror_of.into(),
            index: String::new(),
            files: 0,
            bytes: 0,
            built: 0,
        };
        let folders = [
            folder("work", "", ""),
            folder("photos", "", ""),
            folder("backup", "disk", ""),
            folder("mirror", "", "work"),
        ];
        let ids = |policies: &[Policy]| -> Vec<String> {
            uncovered(policies, &folders)
                .into_iter()
                .map(|l| l.id)
                .collect()
        };
        let everything = report("all", Vec::new()).policy;
        let work = Policy {
            scope: vec!["work".into()],
            ..everything.clone()
        };
        assert_eq!(ids(&[]), ["work", "photos"]);
        assert_eq!(ids(std::slice::from_ref(&work)), ["photos"]);
        assert!(ids(&[work, everything]).is_empty());

        let checked = Checked {
            reports: vec![report("two", vec![at("work", 5, 5)])],
            all: None,
        };
        let under = |covered| safety(Some(Some(&checked)), true, covered).under;
        assert_eq!(under((1, 2)), "1 of 2 folders");
        assert_eq!(under((2, 2)), "All folders copied");
    }

    #[test]
    fn safe_is_said_only_of_files_that_were_checked() {
        let checked = |files, ok| Checked {
            reports: vec![report("two", vec![at("a", files, ok)])],
            all: None,
        };
        let say = |c: &Checked| safety(Some(Some(c)), true, (1, 1)).says;
        assert_eq!(say(&checked(5, 5)), "Safe");
        assert_eq!(say(&checked(5, 4)), "1 file");
        assert_eq!(say(&checked(12_527, 0)), "12,527 files");
        assert_eq!(say(&checked(0, 0)), "No files yet");
        // Still checking, no answer, nothing asked: none of them is safe.
        let all = (1, 1);
        assert!(safety(None, true, all).waiting);
        for not_said in [
            safety(None, true, all),
            safety(Some(None), true, all),
            safety(None, false, all),
        ] {
            assert_ne!(not_said.says, "Safe");
            assert_ne!(not_said.tone, "good");
        }
    }

    #[test]
    fn a_list_that_ends_early_says_how_many_there_are() {
        assert_eq!(how_many(1000, Some(12_223), true), "1,000 of 12,223 files");
        assert_eq!(how_many(1000, None, true), "1,000+ files");
        assert_eq!(how_many(1, Some(1), false), "1 file");
        assert_eq!(how_many(7, None, false), "7 files");
    }

    #[test]
    fn what_a_policy_asks_in_words() {
        let asked = |copies, media, offsite| {
            asks(&Policy {
                copies,
                media,
                offsite,
                ..report("x", Vec::new()).policy
            })
        };
        assert_eq!(asked(3, 2, 1), "3 copies · on 2 disks · 1 in another place");
        assert_eq!(asked(1, 1, 0), "1 copy");
    }

    #[test]
    fn the_kinds_add_up_the_computers_files_and_the_drives_own() {
        let doc = loro::LoroDoc::new();
        let photo = tree::create_file(&doc, None, "cover.png").unwrap();
        tree::set_content(&doc, photo, 5, "H").unwrap();
        let gone = tree::create_file(&doc, None, "old.png").unwrap();
        tree::set_content(&doc, gone, 900, "G").unwrap();
        assert!(tree::trash(&doc, gone).unwrap());
        doc.commit();
        let own = tree::files_under(&doc, "");
        let exts = HashMap::from([("wav".to_string(), (3, 300)), ("png".to_string(), (1, 10))]);
        let got: Vec<(String, u64, u64)> = shares(&exts, &own, &Kinds::from(Vec::new()))
            .into_iter()
            .map(|s| (s.kind, s.files, s.bytes))
            .collect();
        assert_eq!(
            got,
            [("audio".to_string(), 3, 300), ("image".to_string(), 2, 15)]
        );
    }
}
