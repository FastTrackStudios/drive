//! The Projects place: every project at a glance (what it is, what is in it
//! and where, whether it can be had now, what is newest in it), and making
//! one. The words for where a project's folders are serve its own page too.

use app_shell::ui::use_shell;
use dioxus::prelude::*;
use drive_dioxus::comments::ago;
use drive_dioxus::{Doc, Status, use_drive};
use drive_files::projects::{self as proj, Part};
use drive_files::space;
use loro::LoroDoc;
use serde::Deserialize;

use crate::browser::{enc, icon, online, project_icon, use_nav};
use crate::common::{Nothing, Waiting, ask, number};
use crate::nav::{At, Place};
use crate::newest::{Folders, Sources, use_newest, use_sources};

/// A project page's look, and the list's.
pub const STYLE: Asset = asset!("/assets/projects.css");

/// How many projects are drawn, and how many more with each press: each one
/// asks for its newest files.
const AT_ONCE: usize = 24;
/// With more than this many, one is found by typing.
const MANY: usize = 12;

/// The schema.org types a project can be, and what a person calls them.
pub const KINDS: [(&str, &str); 5] = [
    ("Project", "Project"),
    ("MusicRecording", "Song"),
    ("MusicAlbum", "Album"),
    ("Movie", "Video"),
    ("Collection", "Sample library"),
];

/// A project's kind in words: one an app has of its own (`MusicEvent`) by
/// its name, spelled out (`Music event`).
pub fn kind_label(kind: &str) -> String {
    if let Some((_, label)) = KINDS.iter().find(|(k, _)| *k == kind) {
        return (*label).to_string();
    }
    let mut out = String::new();
    for c in kind.chars() {
        if c.is_uppercase() && !out.is_empty() {
            out.push(' ');
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    if out.is_empty() {
        "Project".into()
    } else {
        out
    }
}

// ── where things are, in words ──────────────────────────────────────────

/// Who has a folder of a project.
#[derive(Clone, Debug, PartialEq)]
pub enum Holder {
    /// The org's Drive tree.
    Drive,
    /// A computer or a storage, by name.
    Computer(String),
    /// Another org's computers.
    Org(String),
    /// Nobody any more: the folder it was in is no longer in the registry.
    Gone,
}

/// Where a folder of a project is.
#[derive(Clone, Debug, PartialEq)]
pub struct Spot {
    pub holder: Holder,
    /// `Music / Northlight / Mixes`.
    pub folder: String,
    /// Whether the computer is on (`None`: not known here).
    pub up: Option<bool>,
}

impl Spot {
    /// `Studio Tower · Music / Northlight / Mixes`.
    pub fn words(&self) -> String {
        let holder: &str = match &self.holder {
            Holder::Drive => "Drive",
            Holder::Computer(name) | Holder::Org(name) => name,
            Holder::Gone => return "This folder is gone".into(),
        };
        [holder, self.folder.as_str()]
            .into_iter()
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

/// Whether what is in a project can be had now.
#[derive(Clone, Debug, PartialEq)]
pub enum Reach {
    All,
    /// Not all of it: which computers are off, in words.
    Off(String),
    /// Nothing in it, or nothing known of where it is.
    Unknown,
}

/// The computers, storages and folders of an org, read once for a page.
#[derive(Clone, Debug, Default)]
pub struct Holders {
    locations: Vec<space::Location>,
    devices: Vec<space::Device>,
    storages: Vec<space::Storage>,
    /// The computers that are on.
    up: Vec<String>,
    /// The folders whose computer is on.
    on: Vec<String>,
}

impl Holders {
    /// Of the registry as it is now (the component follows it, and the
    /// computers as they come and go).
    pub fn of(reg: &Doc) -> Self {
        Self::read(&reg.loro(), online(reg))
    }

    fn read(reg: &LoroDoc, mut up: Vec<String>) -> Self {
        up.sort();
        up.dedup();
        let locations = space::locations(reg);
        let on = locations
            .iter()
            .filter(|l| space::location_online(reg, l, &up))
            .map(|l| l.id.clone())
            .collect();
        Self {
            locations,
            on,
            devices: space::devices(reg),
            storages: space::storages(reg),
            up,
        }
    }

    /// Where `part` of a project of `org` is.
    pub fn spot(&self, part: &Part, org: &str) -> Spot {
        let owner = part.space_in(org);
        if owner != org {
            return Spot {
                holder: Holder::Org(owner.to_string()),
                folder: steps("", &part.path),
                up: None,
            };
        }
        if part.in_tree() {
            return Spot {
                holder: Holder::Drive,
                folder: steps("", &part.path),
                up: Some(true),
            };
        }
        let Some(l) = self.locations.iter().find(|l| l.id == part.location) else {
            return Spot {
                holder: Holder::Gone,
                folder: String::new(),
                up: None,
            };
        };
        let name = if l.storage.is_empty() && l.device.is_empty() {
            Some("The owner's computer".to_string())
        } else if l.storage.is_empty() {
            let d = self.devices.iter().find(|d| d.id == l.device);
            d.map(|d| d.name.clone())
        } else {
            let s = self.storages.iter().find(|s| s.id == l.storage);
            s.map(|s| s.name.clone())
        };
        Spot {
            holder: Holder::Computer(name.unwrap_or_else(|| "A computer that is gone".into())),
            folder: steps(&l.name, &part.path),
            up: Some(self.on.contains(&l.id)),
        }
    }

    pub fn spots(&self, parts: &[Part], org: &str) -> Vec<Spot> {
        parts.iter().map(|p| self.spot(p, org)).collect()
    }

    /// Every folder a computer or a storage here shows, in words.
    pub fn places(&self) -> Vec<(String, Place)> {
        let mut out: Vec<_> = self
            .locations
            .iter()
            .map(|l| {
                let top = Part {
                    location: l.id.clone(),
                    ..Part::default()
                };
                let place = Place::Location {
                    loc: l.id.clone(),
                    path: String::new(),
                };
                (self.spot(&top, "").words(), place)
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Where a project's newest files are looked for. With `up`, the files
    /// of the Drive also say whether they can be had now.
    pub fn folders(&self, parts: &[Part], org: &str, up: bool) -> Folders {
        let mut folders = Folders::default();
        for part in parts.iter().filter(|p| p.space_in(org) == org) {
            if part.in_tree() {
                folders.tree.push(part.path.clone());
            } else if let Some(l) = self.locations.iter().find(|l| l.id == part.location) {
                // Of a folder another org shared only the time is known.
                let index = format!("{}{}", l.index, l.built);
                let at = (l.id.clone(), part.path.clone(), index);
                folders.computers.push(at);
            }
        }
        if up {
            folders.up.clone_from(&self.up);
        }
        folders
    }
}

/// A folder's steps, from its location's name down.
fn steps(top: &str, path: &str) -> String {
    std::iter::once(top)
        .chain(path.split('/'))
        .filter(|step| !step.is_empty())
        .collect::<Vec<_>>()
        .join(" / ")
}

/// What a part is called: its label, else its folder's name.
pub fn part_name(part: &Part) -> String {
    let folder = part.path.rsplit('/').next().unwrap_or_default();
    [part.label.trim(), folder]
        .into_iter()
        .find(|n| !n.is_empty())
        .unwrap_or("Folder")
        .to_string()
}

fn each_once(names: impl Iterator<Item = String>) -> Vec<String> {
    let mut out = Vec::new();
    for name in names {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// `Audio`, `Audio and Mixes`, `Audio, Mixes and Photos`, `Audio, Mixes and
/// 3 more`.
fn listed(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [a, b] => format!("{a} and {b}"),
        [a, b, c] => format!("{a}, {b} and {c}"),
        [a, b, more @ ..] => format!("{a}, {b} and {} more", more.len()),
    }
}

/// What is in a project and where, in one line: `Audio, Mixes and 3 more,
/// on Studio Tower and in Drive`. Empty for a project with nothing in it.
fn contents(parts: &[Part], spots: &[Spot]) -> String {
    let on = each_once(spots.iter().filter_map(|s| match &s.holder {
        Holder::Computer(name) => Some(name.clone()),
        _ => None,
    }));
    let mut places = Vec::new();
    if !on.is_empty() {
        places.push(format!("on {}", listed(&on)));
    }
    if spots.iter().any(|s| s.holder == Holder::Drive) {
        places.push("in Drive".to_string());
    }
    let what = listed(&each_once(parts.iter().map(part_name)));
    if places.is_empty() {
        what
    } else {
        format!("{what}, {}", places.join(" and "))
    }
}

/// Whether all of a project can be had now. A part whose files are kept on
/// the server too can, whatever is off.
pub fn reach(parts: &[Part], spots: &[Spot]) -> Reach {
    let off = each_once(
        parts
            .iter()
            .zip(spots)
            .filter_map(|(p, s)| match &s.holder {
                Holder::Computer(name) if s.up == Some(false) && !p.available => Some(name.clone()),
                _ => None,
            }),
    );
    if !off.is_empty() {
        let are = if off.len() == 1 { "is" } else { "are" };
        Reach::Off(format!("{} {are} off", listed(&off)))
    } else if spots.iter().any(|s| s.up.is_some()) {
        Reach::All
    } else {
        Reach::Unknown
    }
}

/// [`Reach`], as a dot and words.
#[component]
pub fn Reachable(reach: Reach) -> Element {
    let (class, words) = match reach {
        Reach::All => ("dot on", "Online".to_string()),
        Reach::Off(words) => ("dot", words),
        Reach::Unknown => return rsx! {},
    };
    rsx! {
        span { class: "reach",
            span { class: "{class}" }
            span { "{words}" }
        }
    }
}

// ── the page ────────────────────────────────────────────────────────────

/// `/shared`: the projects other orgs share with this one.
#[derive(Clone, Default, Deserialize)]
struct SharedHere {
    shared: Vec<Shared>,
}

#[derive(Clone, Deserialize)]
struct Shared {
    org: String,
    project: SharedProject,
}

#[derive(Clone, Deserialize)]
struct SharedProject {
    id: String,
    name: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    parts: Vec<SharedPart>,
}

#[derive(Clone, Deserialize)]
struct SharedPart {
    #[serde(default)]
    label: String,
    #[serde(default)]
    path: String,
}

/// A project as the page shows it.
#[derive(Clone, Debug, PartialEq)]
struct Card {
    at: At,
    name: String,
    /// The icon, by the project's kind.
    kind: String,
    /// `Album`, `Album from fairview`.
    what: String,
    contents: String,
    reach: Reach,
    folders: Folders,
}

impl Card {
    /// Told apart by whose it is and its id.
    fn key(&self) -> String {
        format!("{:?}", self.at)
    }
}

/// One of this org's projects.
fn ours(p: &proj::Project, holders: &Holders, org: &str) -> Card {
    let spots = holders.spots(&p.parts, org);
    Card {
        at: At {
            place: Place::Project(p.id.clone()),
            within: None,
        },
        name: p.name.clone(),
        kind: p.kind.clone(),
        what: kind_label(&p.kind),
        contents: contents(&p.parts, &spots),
        reach: reach(&p.parts, &spots),
        folders: holders.folders(&p.parts, org, false),
    }
}

/// One another org shares: where its folders are is that org's to know.
fn theirs(x: Shared) -> Card {
    let parts: Vec<Part> = x
        .project
        .parts
        .into_iter()
        .map(|p| Part {
            label: p.label,
            path: p.path,
            ..Part::default()
        })
        .collect();
    Card {
        what: format!("{} from {}", kind_label(&x.project.kind), x.org),
        at: At {
            place: Place::Project(x.project.id),
            within: Some(x.org),
        },
        name: x.project.name,
        kind: x.project.kind,
        contents: contents(&parts, &[]),
        reach: Reach::Unknown,
        folders: Folders::default(),
    }
}

/// Whether there is no connection. Each new try says "connecting" for a
/// moment: still none.
pub fn use_lost() -> bool {
    let status = use_drive().status;
    let mut lost = use_signal(|| false);
    use_effect(move || match status() {
        Status::Offline => lost.set(true),
        Status::Online => lost.set(false),
        Status::Connecting => {}
    });
    lost()
}

/// Every project of the org, and those others share with it, by name.
#[component]
pub fn ProjectsPage(space: String) -> Element {
    let from = use_sources(&space);
    let lost = use_lost();
    let mut find = use_signal(String::new);
    let mut room = use_signal(|| AT_ONCE);
    let org = space.clone();
    let shared = use_resource(use_reactive!(|org| async move {
        let url = format!("/shared?org={}", enc(&org));
        ask::<SharedHere>(url).await.unwrap_or_default().shared
    }));
    let holders = Holders::of(&from.reg);
    let mut cards: Vec<Card> = proj::projects(&from.reg.loro())
        .iter()
        .map(|p| ours(p, &holders, &space))
        .chain(shared().unwrap_or_default().into_iter().map(theirs))
        .collect();
    cards.sort_by_key(|c| c.name.to_lowercase());
    let all = cards.len();
    // What was typed counts while there is a field to see it in.
    let wanted = if all > MANY {
        find().trim().to_lowercase()
    } else {
        String::new()
    };
    cards.retain(|c| c.name.to_lowercase().contains(&wanted));
    let found = cards.len();
    rsx! {
        div { class: "pane wide",
            div { class: "projects-head",
                h1 { "Projects" }
                if all > 0 {
                    span { class: "count", "{number(all)}" }
                    NewProject { reg: from.reg.clone() }
                }
                if all > MANY {
                    input {
                        class: "projfind",
                        r#type: "search",
                        placeholder: "Find a project",
                        "aria-label": "Find a project",
                        value: "{find}",
                        oninput: move |e: FormEvent| {
                            find.set(e.value());
                            room.set(AT_ONCE);
                        },
                    }
                }
            }
            if all == 0 {
                if from.reg.synced() && shared.read().is_some() {
                    Nothing { icon: "Package", words: "No projects yet",
                        NewProject { reg: from.reg.clone() }
                    }
                } else if lost {
                    Nothing { icon: "Package", words: "Offline" }
                } else {
                    Waiting {}
                }
            } else if found == 0 {
                Nothing { words: "No project called “{find().trim()}”" }
            }
            div { class: "projcards",
                for c in cards.into_iter().take(room()) {
                    ProjectCard {
                        key: "{c.key()}",
                        card: c,
                        from: from.clone(),
                    }
                }
            }
            if found > room() {
                button {
                    class: "primary ghost projmore",
                    onclick: move |_| room += AT_ONCE,
                    "Show more"
                }
            }
        }
    }
}

/// A project: a press opens it, in a new tab with ⌘/Ctrl.
#[component]
fn ProjectCard(card: Card, from: Sources) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let newest = use_newest(&from, card.folders.clone(), 3).unwrap_or_default();
    let (at, title) = (card.at.clone(), card.name.clone());
    rsx! {
        button {
            class: "projcard",
            onclick: move |e: MouseEvent| {
                let m = e.modifiers();
                if m.meta() || m.ctrl() {
                    crate::shell::open_tab(shell, at.clone(), &title);
                    return;
                }
                match &at.within {
                    Some(org) => nav.go_in(org, at.place.clone()),
                    None => nav.go_home(at.place.clone()),
                }
            },
            img { src: icon(project_icon(&card.kind)), alt: "", draggable: false }
            span { class: "pmain",
                b { "{card.name}" }
                span { class: "s1", "{card.what}" }
                span { class: "projin",
                    if card.contents.is_empty() { "Nothing in it yet" } else { "{card.contents}" }
                }
                Reachable { reach: card.reach.clone() }
                if !newest.is_empty() {
                    span { class: "projnew",
                        for i in newest {
                            span { key: "{i.key()}",
                                span { class: "nm", "{i.name}" }
                                span { class: "when", "{ago(i.mtime)}" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// A button that turns into a field for the new project's name, and opens
/// the project once it is made.
#[component]
fn NewProject(reg: Doc) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let mut naming = use_signal(|| false);
    let mut name = use_signal(String::new);
    let make = use_callback(move |()| {
        let called = name.peek().trim().to_string();
        if called.is_empty() {
            return;
        }
        match reg.edit(|d| proj::add_project(d, &called, "Project").ok()) {
            Some(id) => nav.go_home(Place::Project(id)),
            None => shell.toast(format!("{called} could not be made")),
        }
    });
    if !naming() {
        return rsx! {
            button {
                class: "primary newproj",
                onclick: move |_| {
                    name.set(String::new());
                    naming.set(true);
                },
                "New project"
            }
        };
    }
    rsx! {
        div { class: "projname",
            input {
                placeholder: "Name",
                "aria-label": "The new project's name",
                value: "{name}",
                onmounted: move |e: MountedEvent| async move {
                    let _ = e.data().set_focus(true).await;
                },
                oninput: move |e: FormEvent| name.set(e.value()),
                onkeydown: move |e: KeyboardEvent| match e.key().to_string().as_str() {
                    // Part of writing a word, in an input method.
                    _ if e.is_composing() => {}
                    "Enter" => make.call(()),
                    "Escape" => naming.set(false),
                    _ => {}
                },
            }
            button { class: "primary", disabled: name().trim().is_empty(), onclick: move |_| make.call(()), "Create" }
            button { class: "primary ghost", onclick: move |_| naming.set(false), "Cancel" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn a_list_reads_as_a_person_would_say_it() {
        assert_eq!(listed(&[]), "");
        assert_eq!(listed(&names(&["Audio"])), "Audio");
        assert_eq!(listed(&names(&["Audio", "Mixes"])), "Audio and Mixes");
        assert_eq!(
            listed(&names(&["Audio", "Mixes", "Photos"])),
            "Audio, Mixes and Photos"
        );
        assert_eq!(
            listed(&names(&["Audio", "Mixes", "Photos", "Stems", "Video"])),
            "Audio, Mixes and 3 more"
        );
    }

    #[test]
    fn a_kind_has_a_name_a_person_uses() {
        assert_eq!(kind_label("MusicAlbum"), "Album");
        assert_eq!(kind_label("MusicEvent"), "Music event");
        assert_eq!(kind_label("Setlist"), "Setlist");
        assert_eq!(kind_label(""), "Project");
    }

    /// An org with two computers, and an album on both, in the Drive and on
    /// another org's.
    fn album() -> (LoroDoc, proj::Project) {
        let d = LoroDoc::new();
        for (id, name) in [("tower", "Studio Tower"), ("laptop", "Mia's Laptop")] {
            space::add_device(
                &d,
                &space::Device {
                    id: id.into(),
                    name: name.into(),
                    kind: "computer".into(),
                    os: String::new(),
                    roles: Vec::new(),
                    approved_by: String::new(),
                    added: 1,
                },
            )
            .unwrap();
            space::add_location(
                &d,
                &space::Location {
                    id: format!("{id}-music"),
                    name: "Music".into(),
                    device: id.into(),
                    path: "/music".into(),
                    volume: String::new(),
                    storage: String::new(),
                    mirror_of: String::new(),
                    index: String::new(),
                    files: 0,
                    bytes: 0,
                    built: 0,
                },
            )
            .unwrap();
        }
        let p = proj::add_project(&d, "Paper Boats", "MusicAlbum").unwrap();
        proj::add_part(&d, &p, "Audio", "tower-music", "Paper Boats/Audio").unwrap();
        proj::add_part(&d, &p, "Mixes", "laptop-music", "").unwrap();
        proj::add_part(&d, &p, "Photos", proj::TREE, "Pictures/Boats").unwrap();
        d.commit();
        let album = proj::projects(&d).remove(0);
        (d, album)
    }

    #[test]
    fn a_project_says_what_is_in_it_and_where() {
        let (d, p) = album();
        let holders = Holders::read(&d, vec!["tower".into()]);
        let spots = holders.spots(&p.parts, "studio");
        assert_eq!(
            spots.iter().map(Spot::words).collect::<Vec<_>>(),
            [
                "Studio Tower · Music / Paper Boats / Audio",
                "Mia's Laptop · Music",
                "Drive · Pictures / Boats",
            ]
        );
        assert_eq!(
            contents(&p.parts, &spots),
            "Audio, Mixes and Photos, on Studio Tower and Mia's Laptop and in Drive"
        );
        let folders = holders.folders(&p.parts, "studio", false);
        assert_eq!(folders.tree, ["Pictures/Boats"]);
        assert_eq!(folders.computers.len(), 2);
    }

    #[test]
    fn a_project_can_be_had_while_its_computers_are_on() {
        let (d, p) = album();
        let reach_with = |parts: &[Part], up: &[&str]| {
            reach(parts, &Holders::read(&d, names(up)).spots(parts, "studio"))
        };
        assert_eq!(reach_with(&p.parts, &["laptop", "tower"]), Reach::All);
        assert_eq!(
            reach_with(&p.parts, &["tower"]),
            Reach::Off("Mia's Laptop is off".into())
        );
        assert_eq!(
            reach_with(&p.parts, &[]),
            Reach::Off("Studio Tower and Mia's Laptop are off".into())
        );
        // Kept on the server too: it can be had whatever is off.
        let mut kept = p.parts.clone();
        for part in &mut kept {
            part.available = true;
        }
        assert_eq!(reach_with(&kept, &[]), Reach::All);
        assert_eq!(reach_with(&[], &[]), Reach::Unknown);
        // Another org's folder, and one that is gone: nothing is known.
        let away = Part {
            space: "elsewhere".into(),
            ..p.parts[0].clone()
        };
        let gone = Part {
            location: "sold".into(),
            ..p.parts[0].clone()
        };
        assert_eq!(reach_with(&[away, gone], &[]), Reach::Unknown);
    }

    /// What another org shares says whether its computer is on, not which
    /// one it is.
    #[test]
    fn a_shared_folder_is_on_without_its_computers_name() {
        let d = LoroDoc::new();
        let m = d
            .get_map("locations")
            .ensure_mergeable_map("shared")
            .unwrap();
        m.insert("id", "shared").unwrap();
        m.insert("name", "Mixes").unwrap();
        let part = proj::Part {
            location: "shared".into(),
            ..proj::Part::default()
        };
        for on in [true, false] {
            m.insert("on", on).unwrap();
            let spot = Holders::read(&d, Vec::new()).spot(&part, "");
            assert_eq!(spot.up, Some(on));
            assert_eq!(spot.holder, Holder::Computer("The owner's computer".into()));
        }
    }
}
