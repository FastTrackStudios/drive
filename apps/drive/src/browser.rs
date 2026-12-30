//! The file browser: every place a space keeps files, in one window.
//!
//! The sidebar lists the places: the Drive (the space's own synced tree),
//! each computer and its locations (from their indexes, so a computer that
//! is off can still be browsed), storages, kinds (all audio, every sample
//! instrument, …), and the apps' documents. The middle shows a place as a
//! grid or a list; the inspector shows the picked item: what it is, where
//! its copies are, and what can be done with it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

#[cfg(not(feature = "mobile"))]
use app_shell::ui::{IconView, icons};
use dioxus::prelude::*;
use drive_dioxus::{Doc, Status, doc_name, use_doc, use_docs};
use drive_files::space::SignIn;
use drive_files::{adopt, files_doc, space, space_doc, tree};
use drive_spine as spine;
use drive_spine::kinds::{Kind, Kinds};
use serde::Deserialize;
use serde_json::Value;

const ICONS: Asset = asset!("/assets/icons");

/// An icon of the set, by name (`Audio`, `Folder`, `Laptop`, …).
pub fn icon(name: &str) -> String {
    format!("{ICONS}/{name}.webp")
}

pub use crate::common::human;
use crate::common::{Failed, Nothing, Waiting};
use crate::folder::{FolderHead, InProjects, KeptOn, NewFolder, amount, files_and_size};
pub use crate::items::Items;
use crate::look;
pub use crate::nav::{Nav, Place, Sort, use_nav};
use crate::projects::AsPart;
use crate::shell::browsable;

// ── items ───────────────────────────────────────────────────────────────

/// Where an item comes from.
#[derive(Clone, Debug, PartialEq)]
pub enum Src {
    /// The space's synced tree.
    Tree { id: String, hash: String },
    /// A location's index on the node.
    Index {
        location: String,
        path: String,
        sampled: String,
    },
    /// An app's document.
    Doc { id: String, peers: u32 },
    /// A folder of the Drive tree by its path, where adoptions put one:
    /// an adopted folder, one inside it, or one only on the way to them.
    Logical { path: String },
    /// A file or folder on a computer's disk, browsed live.
    Browse {
        device: String,
        root: String,
        path: String,
    },
}

/// A file, folder or document, as the browser shows it.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub kind: Arc<Kind>,
    pub src: Src,
    /// Where it is, for results from many places: `Studio PC · Samples · /Drums`.
    pub at: String,
    /// Whether its bytes can be read now (a holder is online).
    pub online: bool,
    pub copies: usize,
    /// For at-risk files: what it has (`copies`, `media`, `offsite`).
    pub kept: Option<Value>,
    /// Its bytes on the node (their hash): it can be had, and shared,
    /// while its computer is off.
    pub available: Option<String>,
}

impl Item {
    pub fn key(&self) -> String {
        match &self.src {
            Src::Tree { id, .. } => format!("t{id}"),
            Src::Index { location, path, .. } => format!("i{location}/{path}"),
            Src::Doc { id, .. } => format!("d{id}"),
            Src::Browse { device, root, path } => format!("b{device}:{root}/{path}"),
            Src::Logical { path } => format!("l{path}"),
        }
    }
}

pub fn s(v: &Value, k: &str) -> String {
    v[k].as_str().unwrap_or_default().to_string()
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(p, _)| p)
}

/// A hit from the node's catalog (search, a folder, at-risk files), as it
/// is sent: read straight from the answer's bytes, since a folder can hold
/// tens of thousands.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Hit {
    name: String,
    path: String,
    dir: bool,
    size: u64,
    mtime: i64,
    device_name: String,
    location: String,
    location_name: String,
    sampled: String,
    online: bool,
    copies: Option<usize>,
    available: Option<String>,
    kept: Option<Value>,
}

impl Hit {
    /// The hit as the browser shows it.
    pub fn item(&self, kinds: &Kinds) -> Item {
        Item {
            kind: kinds.of_file(&self.name, self.dir).clone(),
            size: self.size,
            mtime: self.mtime,
            at: format!(
                "{} · {} · /{}",
                self.device_name,
                self.location_name,
                parent_of(&self.path)
            ),
            online: self.online,
            copies: self.copies.unwrap_or(1),
            kept: self.kept.clone(),
            available: self.available.clone(),
            src: Src::Index {
                location: self.location.clone(),
                path: self.path.clone(),
                sampled: self.sampled.clone(),
            },
            name: self.name.clone(),
            dir: self.dir,
        }
    }
}

/// [`Hit::item`] of a hit already read as JSON.
pub fn hit_item(h: &Value, kinds: &Kinds) -> Item {
    Hit::deserialize(h).unwrap_or_default().item(kinds)
}

/// Devices whose agent is connected now (its presence in the registry).
pub fn online(reg: &Doc) -> Vec<String> {
    reg.others()
        .into_iter()
        .filter_map(|p| {
            p.data
                .get("device")
                .and_then(|d| d.as_str())
                .map(str::to_string)
        })
        .collect()
}

/// What a connected agent says it speaks (its presence, protocol 4,
/// docs/protocol.md): its version (3 when it says nothing) and its
/// capabilities (`None`: unknown, an agent of version 3); and which build
/// of Drive it is (`None`: an earlier one, which does not say).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Speaks {
    pub version: u32,
    pub capabilities: Option<Vec<String>>,
    pub build: Option<String>,
}

/// What one presence's data says it speaks; `None` when it is no device's
/// agent (a browser, an app).
pub fn speaks_of(data: &Value) -> Option<(String, Speaks)> {
    let device = data.get("device")?.as_str()?.to_string();
    let build = data["build"].as_str().map(str::to_string);
    let speaks = match data.get("protocol").and_then(Value::as_u64) {
        Some(v) => Speaks {
            version: v as u32,
            capabilities: Some(
                data.get("capabilities")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| c.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
            ),
            build,
        },
        None => Speaks {
            version: 3,
            capabilities: None,
            build,
        },
    };
    Some((device, speaks))
}

/// What each connected device's agent speaks.
pub fn speaking(reg: &Doc) -> std::collections::HashMap<String, Speaks> {
    reg.others()
        .into_iter()
        .filter_map(|p| speaks_of(&p.data))
        .collect()
}

/// Why Drive on `device` wants updating, if it does: it is older than
/// the newest of this space's other connected devices, or (`need`) it said
/// what it can do and an action needs a capability it lacks. `None` when
/// it is not connected or nothing is missing.
pub fn needs_update(
    all: &std::collections::HashMap<String, Speaks>,
    device: &str,
    need: Option<&str>,
) -> Option<String> {
    let it = all.get(device)?;
    if let (Some(cap), Some(caps)) = (need, &it.capabilities)
        && !caps.iter().any(|c| c == cap)
    {
        return Some(format!("its Drive cannot {cap} yet"));
    }
    let newest = all
        .iter()
        .filter(|(d, _)| d.as_str() != device)
        .map(|(_, s)| s.version)
        .max()?;
    (it.version < newest).then(|| {
        format!(
            "it speaks protocol {}, other computers here {newest}",
            it.version
        )
    })
}

/// What is wrong with `device`'s sign-in now, if anything. Nothing is said
/// while this app is not connected: who is here, and what the registry
/// says of it, may be old.
pub fn sign_in(reg: &Doc, status: Status, up: &[String], device: &str) -> Option<SignIn> {
    if status != Status::Online || !reg.synced() {
        return None;
    }
    let live = up.iter().any(|d| d == device);
    space::sign_in(&reg.loro(), device, live, crate::host::now_ms() as i64)
}

/// What to say of a sign-in that ended or is about to.
pub fn sign_in_words(s: SignIn) -> String {
    match s {
        SignIn::Ended(at) => format!("Signed out since {}: run drive sign-in on it", date(at)),
        SignIn::Ending(at) => format!("Sign-in ends {} and is not renewed yet", date(at)),
    }
}

pub fn tree_item(
    e: &tree::Entry,
    path: &str,
    reg: &loro::LoroDoc,
    up: &[String],
    kinds: &Kinds,
) -> Item {
    let holders = if e.dir {
        Vec::new()
    } else {
        space::holders(reg, &e.hash)
    };
    Item {
        kind: kinds.of_file(&e.name, e.dir).clone(),
        size: e.size,
        mtime: e.mtime,
        at: format!("Drive · /{}", parent_of(path)),
        online: holders.iter().any(|(w, _)| w == "node" || up.contains(w)),
        copies: holders.len(),
        kept: None,
        available: holders
            .iter()
            .any(|(w, _)| w == "node")
            .then(|| e.hash.clone()),
        src: Src::Tree {
            id: tree::id_string(e.id),
            hash: e.hash.clone(),
        },
        name: e.name.clone(),
        dir: e.dir,
    }
}

// ── helpers ─────────────────────────────────────────────────────────────

pub async fn get(url: String) -> Option<Value> {
    let (status, bytes) = crate::host::request("GET", &url, None, None).await?;
    if !(200..300).contains(&status) {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

pub fn enc(s: &str) -> String {
    crate::host::enc(s)
}

pub fn date(ms: i64) -> String {
    if ms <= 0 {
        return String::new();
    }
    let (month, day, year) = crate::host::date_parts(ms as f64);
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!("{} {day}, {year}", MONTHS[month as usize % 12])
}

pub fn app_label(app: &str) -> String {
    match app {
        "studio" => "Studio".into(),
        "meals" => "Meals".into(),
        "frame" => "Frame".into(),
        "drive" => "Drive".into(),
        other => {
            let mut c = other.chars();
            c.next().map_or(String::new(), |f| {
                f.to_uppercase().collect::<String>() + c.as_str()
            })
        }
    }
}

/// A device's icon: a server, a phone, a tablet, a laptop or a desktop. An
/// agent says it is a `computer`, so its name and its system tell the rest.
pub fn device_icon(d: &space::Device) -> &'static str {
    let name = d.name.to_lowercase();
    let os = d.os.to_lowercase();
    let has = |parts: &[&str]| parts.iter().any(|p| name.contains(p));
    // Whole words only: a "Microphone PC" is no phone.
    let word = |w: &str| {
        name.split(|c: char| !c.is_alphanumeric())
            .any(|part| part == w)
    };
    if drive_files::placement::Role::of(&d.roles) == drive_files::placement::Role::StorageServer
        || d.kind == "server"
    {
        "Server"
    } else if d.kind == "tablet" || has(&["ipad", "tablet"]) {
        "Tablet"
    } else if d.kind == "phone"
        || os == "ios"
        || os == "android"
        || has(&["iphone"])
        || word("phone")
    {
        "Mobile"
    } else if d.kind == "laptop" || has(&["laptop", "macbook", "notebook", "thinkpad", "voyager"]) {
        "Laptop"
    } else {
        "PC"
    }
}

/// A kind's name for many of it (`Charts`; `Audio` stays `Audio`).
pub fn plural(name: &str) -> String {
    match name {
        "Audio" | "MIDI" | "Code" => name.to_string(),
        _ => format!("{name}s"),
    }
}

/// A project's icon, by its schema.org type.
pub fn project_icon(kind: &str) -> &'static str {
    match kind {
        "MusicRecording" | "MusicComposition" | "MusicAlbum" => "Audio",
        "Movie" | "VideoObject" => "Video",
        "Collection" => "Collection",
        _ => "Package",
    }
}

/// A colour per top-level kind, for the overview's breakdown.
pub fn kind_hue(id: &str) -> u32 {
    match id {
        "audio" => 160,
        "instrument" => 290,
        "project" => 25,
        "chart" => 85,
        "video" => 265,
        "image" => 220,
        "document" => 60,
        "code" => 0,
        "archive" => 245,
        "folder" => 210,
        _ => 300,
    }
}

#[component]
pub fn Content(space: String) -> Element {
    let nav = use_nav();
    let place = (nav.place)();
    let q = (nav.query)();
    if space.is_empty() && browsable(&place) && !matches!(place, Place::App(_)) {
        return rsx! {
            div { class: "pane",
                p { class: "empty",
                    "No space yet. On a computer: "
                    code { "drive-agent init --node <this node>/sync --space home --name \"My PC\"" }
                }
            }
        };
    }
    if !q.trim().is_empty() && (browsable(&place) || place == Place::Overview) {
        return rsx! {
            crate::tags::SearchView { space, q }
        };
    }
    match place {
        Place::Overview => rsx! {
            crate::catalog::Overview { space }
        },
        Place::Drive(folder) => rsx! {
            DriveFolder { space, folder }
        },
        Place::Adopted(path) => rsx! {
            AdoptedFolder { key: "{path}", space, path }
        },
        Place::Location { loc, path } => rsx! {
            LocationFolder { key: "{loc}/{path}", space, loc, path }
        },
        Place::Volume { device, root, path } => rsx! {
            crate::browse::VolumeFolder { key: "{device}{root}/{path}", space, device, root, path }
        },
        Place::Computer(id) => rsx! {
            crate::computer::ComputerPage { key: "{id}", space, id }
        },
        Place::Kind(kind) => rsx! {
            KindView { key: "{kind}", space, kind }
        },
        Place::App(app) => rsx! {
            AppDocs { key: "{app}", app }
        },
        Place::AtRisk(policy) => rsx! {
            crate::catalog::AtRisk { space, policy }
        },
        Place::Projects => rsx! {
            crate::project_list::ProjectsPage { space }
        },
        Place::Project(id) => rsx! {
            crate::projects::ProjectView { key: "{id}", space, id }
        },
        Place::AllOrgs => rsx! {
            crate::orgs::AllOrgs { here: space }
        },
        Place::Protection => rsx! {
            crate::catalog::Protection { space }
        },
        Place::Links => rsx! { crate::links::LinksPage { space } },
        Place::Devices => rsx! {
            crate::files::DevicesPage { space }
        },
        Place::Sites => rsx! {
            crate::sites::SitesPage { space }
        },
        Place::Inbox => rsx! {
            crate::Inbox {}
        },
        Place::Calendar => rsx! {
            crate::Calendar {}
        },
        // One view for the list and an open note: picking another keeps it.
        at @ (Place::Notes | Place::Note(_)) => {
            let open = match at {
                Place::Note(id) => Some(id),
                _ => None,
            };
            rsx! {
                crate::notes::Notes { open }
            }
        }
        Place::Everything => rsx! {
            crate::Everything {}
        },
        Place::Tag(id) => rsx! {
            crate::tags::TagView { space, id }
        },
        Place::Tags => rsx! {
            crate::tags::TagManager { space }
        },
        Place::Rules => rsx! {
            crate::rules::RulesPage { space }
        },
        Place::Rule(id) => rsx! {
            crate::rules::RulePage { key: "{id}", space, id }
        },
    }
}

// ── the views ───────────────────────────────────────────────────────────

/// The links that open an app's document in its app (none for a file).
pub fn app_links(i: &Item, space: &str) -> Vec<String> {
    match &i.src {
        Src::Doc { id, .. } => crate::open::links(&i.kind, space, id),
        _ => Vec::new(),
    }
}

/// Where a folder goes when opened (`None`: not a folder).
pub fn folder_place(i: &Item) -> Option<Place> {
    match &i.src {
        Src::Tree { id, .. } if i.dir => Some(Place::Drive(Some(id.clone()))),
        Src::Index { location, path, .. } if i.dir => Some(Place::Location {
            loc: location.clone(),
            path: path.clone(),
        }),
        Src::Logical { path } if i.dir => Some(Place::Adopted(path.clone())),
        Src::Browse { device, root, path } if i.dir => Some(Place::Volume {
            device: device.clone(),
            root: root.clone(),
            path: path.clone(),
        }),
        _ => None,
    }
}

pub fn copies_label(i: &Item) -> Option<(String, &'static str)> {
    if i.dir
        || matches!(
            i.src,
            Src::Doc { .. } | Src::Browse { .. } | Src::Logical { .. }
        )
    {
        return None;
    }
    if let Some(k) = &i.kept {
        return Some((
            format!(
                "{} cop{} · {} offsite",
                k["copies"],
                if k["copies"] == 1 { "y" } else { "ies" },
                k["offsite"]
            ),
            "warn",
        ));
    }
    Some(match i.copies {
        0 => ("uploading".into(), "warn"),
        // Nothing asks for more (`kept` says when something does).
        1 => return None,
        n => (format!("{n} copies"), "ok"),
    })
}

/// A folder before anything of it is known: its rows come in where they
/// will be, under the head's height.
#[component]
fn NotYet() -> Element {
    rsx! {
        FolderHead { amount: "" }
        Waiting {}
    }
}

/// The space's synced tree at a folder: upload here, make folders.
#[component]
fn DriveFolder(space: String, folder: Option<String>) -> Element {
    let nav = use_nav();
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let spine_doc = use_doc(spine::SPINE);
    let hands = crate::item_menu::use_hands(&space);
    // The folder itself (`None`: the top, or it is gone).
    let own = use_memo({
        let (files, reg, spine_doc) = (files.clone(), reg.clone(), spine_doc.clone());
        use_reactive!(|folder| {
            let f = files.loro();
            let e = folder.as_deref().and_then(tree::parse_id);
            let e = e.and_then(|id| tree::entry(&f, id))?;
            let kinds = Kinds::load(&spine_doc.loro());
            let path = tree::path_of(&f, e.id);
            Some(tree_item(&e, &path, &reg.loro(), &online(&reg), &kinds))
        })
    });
    let items = use_memo({
        let (files, reg) = (files.clone(), reg.clone());
        use_reactive!(|folder| {
            let cur = folder.as_deref().and_then(tree::parse_id);
            let kinds = Kinds::load(&spine_doc.loro());
            in_drive(&files.loro(), &reg.loro(), &online(&reg), &kinds, cur)
        })
    });
    let on_menu = use_callback(move |at: (f64, f64)| {
        if let Some(own) = own.peek().as_ref() {
            hands.drive_folder_menu(own, at);
        }
    });
    // Through the shared uploads: their progress is the phone's accessory
    // too (crate::mobile).
    let uploads = crate::mobile::use_uploads();
    let cur = folder.as_deref().and_then(tree::parse_id);
    let synced = files.synced();
    if folder.is_some() && own.read().is_none() {
        return rsx! {
            if synced {
                Nothing { icon: "Folder", words: "This folder is gone",
                    button { class: "primary ghost", onclick: move |_| nav.go(Place::Drive(None)), "Open Drive" }
                }
            } else {
                NotYet {}
            }
        };
    }
    let upload = {
        let files = files.clone();
        let reg = reg.clone();
        move |e: FormEvent| {
            crate::mobile::upload_files(files.clone(), reg.clone(), cur, e.files(), uploads)
        }
    };
    let f = files.loro();
    // Offline, what was kept of the Drive is as good as an answer.
    let known = synced || tree::count(&f, None) > 0;
    let trash = cur.is_some_and(|c| tree::in_trash(&f, c));
    let bin = trash && cur.is_some_and(|c| tree::parent_of(&f, c).is_none());
    let path = cur.map(|c| tree::path_of(&f, c)).unwrap_or_default();
    let copies = cur.map(|c| crate::folder::working_copies_of(&reg.loro(), &f, c));
    rsx! {
        FolderHead {
            amount: amount(&items.read()),
            on_menu: (cur.is_some() && !bin && nav.within.read().is_none()).then_some(on_menu),
            span { class: "fbadges",
                if !path.is_empty() {
                    InProjects { reg: reg.clone(), folder: AsPart::new(drive_files::projects::TREE, &path, "") }
                }
                for name in copies.unwrap_or_default() {
                    span { key: "{name}", class: "fbadge",
                        span { "Working copy on {name}" }
                    }
                }
            }
            if !trash {
                NewFolder { key: "{path}", files: files.clone(), cur }
                label { class: "primary uploadbtn",
                    "Upload"
                    input { r#type: "file", multiple: true, onchange: upload }
                }
            }
        }
        crate::working::FolderState { files: files.clone(), reg: reg.clone(), folder: cur }
        Items {
            items,
            show_at: false,
            empty: if bin { "The trash is empty" } else { "This folder is empty" },
            icon: if bin { "Trash" } else { "Folder" },
            loading: !known,
        }
    }
}

/// What a folder of the space's tree holds (`None`: the top), with the
/// folders adoptions put there (docs/adopt.md): an adopted folder hides a
/// tree entry of the same name, as in the mount.
fn in_drive(
    files: &loro::LoroDoc,
    reg: &loro::LoroDoc,
    up: &[String],
    kinds: &Kinds,
    cur: Option<loro::TreeID>,
) -> Vec<Item> {
    let base = cur.map(|c| tree::path_of(files, c)).unwrap_or_default();
    let added = adopt::names_in(&adopt::adoptions(reg), &base);
    let mut items: Vec<Item> = tree::children(files, cur)
        .iter()
        .map(|e| tree_item(e, &adopt::join(&base, &e.name), reg, up, kinds))
        .filter(|i| !added.iter().any(|(n, point)| *point && *n == i.name))
        .collect();
    for (name, point) in added {
        if items.iter().any(|i| i.dir && i.name == name) {
            continue;
        }
        let path = adopt::join(&base, &name);
        let at = if point {
            adopted_where(reg, &path).map_or(String::new(), |w| format!("on {w}"))
        } else {
            String::new()
        };
        items.push(logical_folder(name, path, at, kinds));
    }
    items
}

/// Where an adopted folder's files are: `Studio PC · Songs` (its
/// device, or storage, and its location).
fn adopted_where(r: &loro::LoroDoc, at: &str) -> Option<String> {
    let a = adopt::adoptions(r).into_iter().find(|a| a.at == at)?;
    let l = space::locations(r)
        .into_iter()
        .find(|l| l.id == a.location)?;
    Some(format!("{} · {}", holder_of(r, &l), l.name))
}

/// The computer, or the storage, that has a location's files.
fn holder_of(r: &loro::LoroDoc, l: &space::Location) -> String {
    if l.storage.is_empty() && l.device.is_empty() {
        // Another org's: which computer has it is not said.
        "the owner's computer".to_string()
    } else if l.storage.is_empty() {
        space::devices(r)
            .into_iter()
            .find(|d| d.id == l.device)
            .map_or(l.device.clone(), |d| d.name)
    } else {
        space::storages(r)
            .into_iter()
            .find(|s| s.id == l.storage)
            .map_or(l.storage.clone(), |s| s.name)
    }
}

/// A folder of the Drive tree by its path (adopted, or on the way).
fn logical_folder(name: String, path: String, at: String, kinds: &Kinds) -> Item {
    Item {
        kind: kinds.of_file(&name, true).clone(),
        size: 0,
        mtime: 0,
        at,
        online: true,
        copies: 0,
        kept: None,
        available: None,
        src: Src::Logical { path },
        name,
        dir: true,
    }
}

/// A folder of the Drive tree that adoptions put there (docs/adopt.md),
/// listed by the node: an adopted folder's files come from its location's
/// index and are read through that location, so they open, preview and
/// download as a computer's files do.
#[component]
fn AdoptedFolder(space: String, path: String) -> Element {
    let nav = use_nav();
    let hands = crate::item_menu::use_hands(&space);
    let reg = use_doc(space_doc(&space));
    let spine_doc = use_doc(spine::SPINE);
    let kinds = Kinds::load(&spine_doc.loro());
    let (sp, pt) = (space.clone(), path.clone());
    // Refetched when the space document moves (an index came in, an
    // adoption changed).
    let version = format!("{:?}", reg.loro().oplog_vv());
    let mut listing = use_resource(use_reactive!(|(sp, pt, version)| async move {
        let _ = version;
        let url = format!("/tree?space={}&path={}", enc(&sp), enc(&pt));
        crate::browse::get_any(url).await
    }));
    let answer = listing();
    let waiting = answer.is_none();
    let (code, v) = answer.flatten().unwrap_or((0, Value::Null));
    let items: Vec<Item> = v["entries"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|e| {
            let name = s(e, "name");
            let logical = s(e, "logical");
            let dir = e["dir"].as_bool() == Some(true);
            match (s(e, "source").as_str(), e["location"].is_string()) {
                // A location's file or folder (inside an adopted folder).
                ("adopted", true) => {
                    let mut i = hit_item(e, &kinds);
                    if dir {
                        i.src = Src::Logical { path: logical };
                    }
                    i
                }
                ("tree", _) => Item {
                    kind: kinds.of_file(&name, dir).clone(),
                    size: e["size"].as_u64().unwrap_or(0),
                    mtime: e["mtime"].as_i64().unwrap_or(0),
                    at: format!("Drive · /{path}"),
                    online: true,
                    copies: 1,
                    kept: None,
                    available: None,
                    src: Src::Tree {
                        id: s(e, "id"),
                        hash: s(e, "hash"),
                    },
                    name,
                    dir,
                },
                // An adopted folder, or one on the way to adoptions.
                _ => {
                    let w = &e["where"];
                    let at = if w.is_object() {
                        format!("on {} · {}", s(w, "device_name"), s(w, "location_name"))
                    } else {
                        String::new()
                    };
                    logical_folder(name, logical, at, &kinds)
                }
            }
        })
        .collect();
    // Which computer the adopted folder is on, and where there.
    let here = Some(v["where"].clone()).filter(Value::is_object);
    let on_menu = use_callback({
        let (here, path) = (here.clone(), path.clone());
        move |at: (f64, f64)| {
            if let Some(w) = &here {
                let name = path.rsplit('/').next().unwrap_or_default();
                hands.location_menu(&s(w, "location"), &s(w, "path"), name, at);
            }
        }
    });
    rsx! {
        FolderHead {
            amount: amount(&items),
            on_menu: here.is_some().then_some(on_menu),
            span { class: "fbadges",
                if let Some(w) = &here {
                    KeptOn { name: s(w, "device_name"), on: w["online"] == true, path: s(w, "real") }
                    InProjects { reg: reg.clone(), folder: AsPart::new(&s(w, "location"), &s(w, "path"), "") }
                }
            }
        }
        if waiting || (200..300).contains(&code) {
            Items { items, show_at: false, empty: "This folder is empty", loading: waiting }
        } else if code == 404 {
            Nothing { icon: "Folder", words: "This folder is gone",
                button { class: "primary ghost", onclick: move |_| nav.go(Place::Drive(None)), "Open Drive" }
            }
        } else {
            Failed {
                words: "This folder could not be read",
                on_again: move |()| {
                    listing.clear();
                    listing.restart();
                },
            }
        }
    }
}

/// A folder of a location as the node last sent it (`None`: it did not
/// answer).
type Folder = Option<Rc<Vec<Hit>>>;

thread_local! {
    /// The folders read lately, the latest last: one gone back to is on
    /// screen at once, and read again behind it.
    static LATELY: RefCell<Vec<(String, Rc<Vec<Hit>>)>> = const { RefCell::new(Vec::new()) };
}

/// How many folders are kept so.
const LATELY_MAX: usize = 24;

fn lately(key: &str) -> Folder {
    LATELY.with_borrow(|l| l.iter().find(|(k, _)| k == key).map(|(_, f)| f.clone()))
}

fn keep_lately(key: String, folder: Rc<Vec<Hit>>) {
    LATELY.with_borrow_mut(|l| {
        l.retain(|(k, _)| *k != key);
        if l.len() >= LATELY_MAX {
            l.remove(0);
        }
        l.push((key, folder));
    });
}

/// A folder of a location, from the node's index of it.
async fn read_folder(space: &str, loc: &str, path: &str) -> Folder {
    #[derive(Deserialize)]
    struct Answer {
        entries: Vec<Hit>,
    }
    let url = format!(
        "/list?space={}&location={}&path={}",
        enc(space),
        enc(loc),
        enc(path)
    );
    let (status, bytes) = crate::host::request("GET", &url, None, None).await?;
    if !(200..300).contains(&status) {
        return None;
    }
    let answer: Answer = serde_json::from_slice(&bytes).ok()?;
    Some(Rc::new(answer.entries))
}

/// The names of the folders in a location's folder: as it was read lately,
/// or read now.
pub async fn folders_of(space: &str, loc: &str, path: &str) -> Vec<String> {
    let key = format!("{space}/{loc}/{path}");
    let folder = match lately(&key) {
        Some(known) => Some(known),
        None => read_folder(space, loc, path).await,
    };
    let Some(folder) = folder else {
        return Vec::new();
    };
    let dirs = folder.iter().filter(|h| h.dir).map(|h| h.name.clone());
    let dirs = dirs.collect();
    keep_lately(key, folder);
    dirs
}

/// A folder of a location's index (the computer may be off).
#[component]
fn LocationFolder(space: String, loc: String, path: String) -> Element {
    let nav = use_nav();
    let hands = crate::item_menu::use_hands(&space);
    let reg = use_doc(space_doc(&space));
    let spine_doc = use_doc(spine::SPINE);
    let r = reg.loro();
    let locations = space::locations(&r);
    let l = locations.iter().find(|x| x.id == loc).cloned();
    // Refetched whenever the location's index changes.
    let holder_up = l
        .as_ref()
        .is_some_and(|l| space::location_online(&r, l, &online(&reg)));
    let index = (
        l.as_ref()
            .map(|l| (l.index.clone(), l.built))
            .unwrap_or_default(),
        holder_up,
    );
    let key = format!("{space}/{loc}/{path}");
    let kept = use_hook(|| CopyValue::new(lately(&key)));
    let (sp, lc, pt) = (space.clone(), loc.clone(), path.clone());
    let mut rows = use_resource(use_reactive!(|(sp, lc, pt, index)| {
        let key = key.clone();
        async move {
            let _ = index;
            let folder = read_folder(&sp, &lc, &pt).await;
            if let Some(f) = &folder {
                keep_lately(key, f.clone());
            }
            folder
        }
    }));
    let items = use_memo(move || {
        let kinds = Kinds::load(&spine_doc.loro());
        let folder = rows
            .read()
            .clone()
            .flatten()
            .or_else(|| kept.peek().clone());
        folder.map(|f| f.iter().map(|h| h.item(&kinds)).collect::<Vec<Item>>())
    });
    let read = items.read().is_some();
    let failed = !read && rows.read().is_some();
    let listed = use_memo(move || items.read().clone().unwrap_or_default());
    let top = path.trim_matches('/').is_empty();
    let name = path
        .rsplit('/')
        .next()
        .filter(|x| !x.is_empty())
        .or(l.as_ref().map(|l| l.name.as_str()))
        .unwrap_or_default()
        .to_string();
    let on_menu = use_callback({
        let (loc, path) = (loc.clone(), path.clone());
        move |at: (f64, f64)| hands.location_menu(&loc, &path, &name, at)
    });
    let synced = reg.synced();
    let Some(l) = l else {
        return rsx! {
            if synced {
                Nothing { icon: "Folder", words: "This folder is no longer in Drive",
                    button { class: "primary ghost", onclick: move |_| nav.go(Place::Devices), "All computers" }
                }
            } else {
                NotYet {}
            }
        };
    };
    let up = holder_up;
    let holder = holder_of(&r, &l);
    let out = !top && crate::folder::left_out(&r, &loc, &path);
    let held = if top && l.index.is_empty() && l.built == 0 {
        String::new()
    } else if !top || l.files == 0 {
        amount(&listed.read())
    } else {
        let bytes = u64::try_from(l.bytes).unwrap_or(0);
        files_and_size(usize::try_from(l.files).unwrap_or(0), bytes)
    };
    let nothing = read && listed.read().is_empty();
    let empty = if l.index.is_empty() && l.built == 0 {
        "This folder is still being read".to_string()
    } else {
        "This folder is empty".to_string()
    };
    rsx! {
        FolderHead { amount: held, on_menu,
            span { class: "fbadges",
                KeptOn {
                    name: holder,
                    // Who is on comes in with the document.
                    on: (up || synced).then_some(up),
                    path: l.path.clone(),
                }
                InProjects { reg: reg.clone(), folder: AsPart::new(&loc, &path, "") }
            }
        }
        crate::working::PlaceState { space: space.clone(), location: loc.clone(), path: path.clone() }
        if failed {
            Failed {
                words: "This folder could not be read",
                on_again: move |()| {
                    rows.clear();
                    rows.restart();
                },
            }
        } else if nothing && out {
            Nothing { icon: "Folder", words: "This folder is left out of search",
                button {
                    class: "primary ghost",
                    onclick: move |_| {
                        reg.edit(|d| {
                            let pattern = space::folder_pattern(&path);
                            let _ = space::set_ignored(d, &loc, &pattern, false);
                        });
                    },
                    "Include in search"
                }
            }
        } else {
            Items {
                items: listed,
                show_at: false,
                empty,
                loading: !read,
            }
        }
    }
}

/// Every file of a kind, on every computer and in the Drive (not in its
/// Trash).
#[component]
fn KindView(space: String, kind: String) -> Element {
    let spine_doc = use_doc(spine::SPINE);
    let reg = use_doc(space_doc(&space));
    let r = reg.loro();
    // Both are asked again once a computer has sent what it has now.
    let built = space::locations(&r)
        .iter()
        .fold(0u64, |sum, l| sum.wrapping_add(l.built as u64));
    let own = crate::catalog::use_own_files(&space);
    let kinds = Kinds::load(&spine_doc.loro());
    let exts = kinds.extensions_of(&kind);
    let (answer, again) = crate::page::use_answer::<Value>(
        format!(
            "/search?space={}&exts={}&limit={LISTED}",
            enc(&space),
            enc(&exts.join(","))
        ),
        built,
    );
    // The list ends at a limit; how many there are is the totals' to say.
    let (stats, _) =
        crate::page::use_answer::<Value>(format!("/stats?space={}", enc(&space)), built);
    let up = online(&reg);
    let family: Vec<String> = kinds.family(&kind).iter().map(|k| k.id.clone()).collect();
    let mut items: Vec<Item> = own
        .iter()
        .filter(|(_, e)| family.contains(&kinds.of_file(&e.name, e.dir).id))
        .map(|(p, e)| tree_item(e, p, &r, &up, &kinds))
        .collect();
    let mine = items.len();
    let found = answer.as_ref().and_then(|a| a.as_ref());
    items.extend(
        found
            .and_then(|v| v["results"].as_array())
            .into_iter()
            .flatten()
            .map(|h| hit_item(h, &kinds)),
    );
    // A file kept on several computers is one file.
    let items = crate::results::once(items, crate::results::Same::Named);
    let k = kinds.get(&kind).clone();
    let total = stats.flatten().map(|v| {
        let of = |e: &String| v["exts"][e.as_str()][0].as_u64().unwrap_or(0) as usize;
        mine + exts.iter().map(of).sum::<usize>()
    });
    let note =
        found.map(|_| crate::catalog::how_many(items.len(), total, items.len() - mine >= LISTED));
    rsx! {
        FolderHead { amount: note.unwrap_or_default(),
            span { class: "fbadges" }
        }
        if matches!(answer, Some(None)) {
            Failed { words: crate::page::UNREACHABLE, on_again: again }
        } else if answer.is_none() && items.is_empty() {
            div { class: "pg",
                crate::common::Waiting { rows: 8 }
            }
        } else {
            Items {
                items,
                show_at: true,
                empty: format!("No {} yet", plural(&k.name).to_lowercase()),
                icon: k.icon.clone(),
                loading: answer.is_none(),
            }
        }
    }
}

/// How many files a kind's page lists: as many as the node gives at once.
const LISTED: usize = 1000;

/// An app's documents, each with its kind and a way to open it.
#[component]
fn AppDocs(app: String) -> Element {
    let spine_doc = use_doc(spine::SPINE);
    let docs = use_docs(format!("{app}:"));
    let kinds = Kinds::load(&spine_doc.loro());
    let items: Vec<Item> = docs()
        .iter()
        .map(|d| {
            let kind = kinds.of_doc(&d.id).clone();
            Item {
                name: doc_name(Some(&kind), d),
                dir: false,
                size: d.bytes,
                mtime: 0,
                at: app_label(&app),
                online: true,
                copies: 1,
                kept: None,
                available: None,
                src: Src::Doc {
                    id: d.id.clone(),
                    peers: d.peers,
                },
                kind,
            }
        })
        .collect();
    let mut by_kind: Vec<String> = items.iter().map(|i| i.kind.name.clone()).collect();
    by_kind.sort();
    by_kind.dedup();
    rsx! {
        div { class: "viewhead",
            div { class: "kindtitle",
                img { src: icon("Widget"), alt: "" }
                h1 { "{app_label(&app)}" }
                span { class: "count", "{items.len()} documents · {by_kind.join(\", \")}" }
            }
        }
        Items { items, show_at: false, empty: "No documents yet.", loading: false }
    }
}

// ── the inspector ───────────────────────────────────────────────────────

/// `url` when it is safe to put in an `href`: http(s) or a same-origin
/// path, never `javascript:`, `data:` or a protocol-relative URL.
pub(crate) fn safe_href(url: String) -> Option<String> {
    let t = url.trim();
    if t.starts_with("https://")
        || t.starts_with("http://")
        || (t.starts_with('/') && !t.starts_with("//"))
    {
        Some(t.to_string())
    } else {
        None
    }
}

/// Where an item is, as steps into it: `Studio PC › Samples › Drums`.
fn steps_to(at: &str) -> String {
    let (place, folder) = at.split_once(" · /").unwrap_or((at, ""));
    place
        .trim_start_matches("on ")
        .split(" · ")
        .chain(folder.split('/'))
        .filter(|step| !step.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" › ")
}

/// The picked item: what it is, where it and its copies are, its tags and
/// comments. On a phone it is a sheet, over the page or over the open file.
#[component]
pub fn Inspector(space: String) -> Element {
    let mut nav = use_nav();
    let reg = use_doc(space_doc(&space));
    if crate::select::marks(nav).count() > 1 {
        return rsx! {
            crate::together::Together { space }
        };
    }
    let phone = app_shell::ui::use_shell().form() == app_shell::ui::FormFactor::Phone;
    // Its own element id: several open tabs (or the phone sheet beside a
    // hidden pane) each have a player, and the comments must pin to and
    // seek the one beside them (drive#64).
    let own_player = use_hook(review_player_id);
    let Some(item) = (nav.selected)().map(|i| look::as_of_now(i, &reg)) else {
        return rsx! {
            aside { class: "inspector",
                p { class: "empty", "Pick a file to see what it is and where its copies are." }
            }
        };
    };
    let r = reg.loro();
    let up = online(&reg);
    let download = file_url(&item, &space);
    let links = app_links(&item, &space);
    // In a browser a page is a link, so it can open in a new tab.
    let app_page = links.first().filter(|_| !crate::open::NATIVE).cloned();
    let app_page = app_page.and_then(safe_href);
    let place = match &item.src {
        Src::Doc { .. } => app_label(&item.kind.app),
        _ => steps_to(&item.at),
    };
    let kind = look::view_kind(&item).filter(|_| download.is_some());
    let media = matches!(
        kind,
        Some(drive_view::ViewKind::Audio | drive_view::ViewKind::Video)
    );
    // In a phone's web view the viewers are the system's, on Open.
    // The open file has the picture (and the one player) already; a phone's
    // sheet is for the words. A sound or a video is only read once played,
    // when it is not cheap to.
    let looking = (nav.preview)();
    let shown = !cfg!(feature = "mobile")
        && kind.is_some()
        && !looking
        && (media || (cheap(&item) && !phone));
    let player = if looking {
        media.then(|| look_player_id(nav))
    } else {
        media.then_some(own_player)
    };
    let away = look::lookable(&item) && download.is_none() && !item.online;
    let big_thumb = sidecar_url(&item, &space, drive_sidecars::Kind::Thumb1024);
    // One bright button: its app's, or else Open, or else Share….
    let in_app = app_page.is_some() || !links.is_empty();
    let opens = kind.is_some() && !looking;
    let page = rsx! {
        // Another item is another page: at its top, and with none of the
        // words begun on the last one.
        aside { key: "{item.key()}", class: "inspector",
            div { class: "ihead",
                button { class: "x", title: "Close", onclick: move |_| nav.selected.set(None), "✕" }
            }
            if let Some(url) = download.clone().filter(|_| shown) {
                div { class: "ipreview",
                    drive_view::Viewer {
                        key: "{url}",
                        kind: item.kind.id.clone(),
                        parent: item.kind.parent.clone(),
                        name: item.name.clone(),
                        url,
                        size: item.size,
                        bearer: drive_dioxus::auth::bearer(),
                        compact: true,
                        light: !cheap(&item),
                        peaks: sidecar_url(&item, &space, drive_sidecars::Kind::Peaks),
                        poster: big_thumb.clone(),
                        player: player.clone(),
                    }
                }
            } else {
                KindIcon { key: "{item.key()}", icon: icon(&item.kind.icon), thumb: big_thumb.clone(), class: "ibox" }
            }
            h2 { class: "iname", "{item.name}" }
            span { class: "ikind", "{look::what(&item)}" }
            div { class: "iacts",
                if let Some(href) = app_page {
                    a { class: "primary", href: "{href}", "Open in {app_label(&item.kind.app)}" }
                } else if !links.is_empty() {
                    button { class: "primary", onclick: move |_| crate::open::open(&links),
                        "Open in {app_label(&item.kind.app)}"
                    }
                }
                if opens {
                    button {
                        class: if in_app { "primary ghost" } else { "primary" },
                        onclick: move |_| {
                            nav.info.set(false);
                            nav.preview.set(true);
                        },
                        "Open"
                    }
                }
                if let Some(url) = download.clone() {
                    look::Download { url, name: item.name.clone() }
                }
                crate::send::SendButton { space: space.clone(), item: item.clone(), quiet: in_app || opens }
                if away {
                    look::IsOff { keeper: look::keeper(&item, &reg) }
                }
                crate::item_menu::ItemMore { space: space.clone(), item: item.clone() }
            }
            crate::links::ItemLinks { space: space.clone(), item: item.clone() }
            section { class: "isec",
                h4 { "Details" }
                if !place.is_empty() {
                    Row { k: "Where", v: place }
                }
                if let Src::Tree { id, .. } = &item.src {
                    crate::working::OnDiskRow { space: space.clone(), id: id.clone() }
                }
                if item.mtime > 0 {
                    Row { k: "Modified", v: date(item.mtime) }
                }
                if let Src::Doc { peers, .. } = &item.src {
                    if *peers > 0 {
                        Row { k: "Open now", v: format!("{peers}") }
                    }
                }
                match item.src.clone() {
                    Src::Index { sampled, .. } if !item.dir && !sampled.is_empty() => rsx! {
                        IndexCopies { space: space.clone(), sampled, size: item.size, item: item.clone() }
                    },
                    Src::Tree { hash, .. } if !item.dir => rsx! {
                        TreeCopies { reg: reg.clone(), hash, up: up.clone() }
                    },
                    _ => rsx! {},
                }
            }
            if let Some(k) = &item.kept {
                section { class: "isec warn",
                    h4 { "Not safe yet" }
                    Row { k: "Copies", v: k["copies"].to_string() }
                    Row { k: "Kinds of disk", v: k["media"].to_string() }
                    Row { k: "In another place", v: k["offsite"].to_string() }
                }
            }
            if let Src::Doc { id, .. } = &item.src {
                crate::projects::DocProjects { reg: reg.clone(), doc_id: id.clone() }
                crate::history::DocHistory { id: id.clone() }
            }
            if let Src::Tree { id, .. } = &item.src {
                if !item.dir {
                    KeepOn { reg: reg.clone(), id: id.clone(), devices: space::devices(&r) }
                }
            }
            crate::folder_keep::FolderKeep { key: "{item.key()}", space: space.clone(), item: item.clone() }
            crate::browse::InspectorActions { key: "{item.key()}", space: space.clone(), item: item.clone() }
            crate::tags::ItemTags { key: "{item.key()}", space: space.clone(), item: item.clone() }
            if !item.dir {
                ItemComments { space: space.clone(), item: item.clone(), player }
            }
        }
    };
    rsx! {
        {page}
    }
}

/// Files read from a computer (through its agent) for the inspector's
/// picture without asking; bigger ones wait to be opened.
const INLINE_FROM_DEVICE: u64 = 8 << 20;

/// Whether reading it costs little: it is on the node, or small.
pub fn cheap(item: &Item) -> bool {
    matches!(item.src, Src::Tree { .. })
        || item.available.is_some()
        || item.size <= INLINE_FROM_DEVICE
}

/// Where a file's bytes can be read now: the node's copy, or its computer
/// through the node (`None`: nowhere reachable, or not a file).
pub fn file_url(item: &Item, space: &str) -> Option<String> {
    if item.dir {
        return None;
    }
    match &item.src {
        Src::Tree { hash, .. } => (item.online && !hash.is_empty())
            .then(|| format!("/blobs/{hash}?name={}", enc(&item.name))),
        Src::Index { location, path, .. } => match &item.available {
            Some(h) => Some(format!("/blobs/{h}?name={}", enc(&item.name))),
            None => item.online.then(|| {
                format!(
                    "/fetch/{}/{}?path={}&cap=stay-home",
                    enc(space),
                    enc(location),
                    enc(path)
                )
            }),
        },
        Src::Doc { .. } | Src::Logical { .. } => None,
        Src::Browse { device, root, path } => item
            .online
            .then(|| crate::browse::file_url(space, device, root, path, &item.name)),
    }
}

/// Where an item's sidecar (a thumbnail, its waveform peaks) is read:
/// by its content key, with what the node needs to have it made when it is
/// missing (the file's name; for a computer's file, where it is, and its
/// copy on the node if there is one). `None`: nothing derives from it.
pub fn sidecar_url(item: &Item, space: &str, kind: drive_sidecars::Kind) -> Option<String> {
    if item.dir || !drive_sidecars::kinds_for(&item.name).contains(&kind) {
        return None;
    }
    let name = enc(&item.name);
    match &item.src {
        Src::Tree { hash, .. } if !hash.is_empty() => Some(format!(
            "{}?name={name}",
            drive_sidecars::url(&drive_sidecars::full_key(hash), kind)
        )),
        Src::Index {
            location,
            path,
            sampled,
        } if !sampled.is_empty() => {
            let mut u = format!(
                "{}?name={name}&space={}&location={}&path={}&cap=stay-home",
                drive_sidecars::url(&drive_sidecars::sampled_key(sampled), kind),
                enc(space),
                enc(location),
                enc(path)
            );
            if let Some(h) = &item.available {
                u.push_str(&format!("&hash={h}"));
            }
            Some(u)
        }
        Src::Browse { device, root, path } => Some(crate::browse::sidecar_url(
            space, device, root, path, item, kind,
        )),
        _ => None,
    }
}

thread_local! {
    /// Thumbnails asked for that the node could not give, and when: most
    /// sounds have no picture, and scrolling past them again asks nothing.
    static NO_THUMB: RefCell<HashMap<String, f64>> = RefCell::default();
}

/// How long a missing thumbnail is not asked for again (its computer can
/// come back).
const NO_THUMB_MS: f64 = 5.0 * 60_000.0;

fn no_thumb(url: &str) -> bool {
    NO_THUMB.with_borrow(|n| {
        n.get(url)
            .is_some_and(|at| crate::host::now_ms() - at < NO_THUMB_MS)
    })
}

/// An item's icon, with its thumbnail over it once that has loaded (lazily:
/// only when it scrolls into view). No thumbnail, or none can be made: the
/// icon stays.
#[component]
pub fn KindIcon(icon: String, thumb: Option<String>, #[props(default)] class: String) -> Element {
    // A phone's web view reaches no node, and an image of a native app says
    // not who is signed in: the picture itself, once it is here.
    #[cfg(any(feature = "mobile", feature = "native"))]
    let thumb = crate::pictures::use_picture(thumb);
    let mut loaded = use_signal(|| false);
    let mut failed = use_signal(|| false);
    // Another item in this place (a list re-sorted): start over.
    let mut was = use_signal(|| thumb.clone());
    if *was.peek() != thumb {
        was.set(thumb.clone());
        loaded.set(false);
        failed.set(false);
    }
    let shown = thumb.filter(|t| !failed() && !no_thumb(t));
    let has = loaded() && shown.is_some();
    rsx! {
        span { class: format!("kbox {class}{}", if has { " has" } else { "" }),
            img { class: "kicon", src: "{icon}", alt: "", draggable: false }
            if let Some(t) = shown {
                img {
                    class: "thumb",
                    src: "{t}",
                    alt: "",
                    loading: "lazy",
                    decoding: "async",
                    draggable: false,
                    onload: move |_| loaded.set(true),
                    onerror: {
                        let t = t.clone();
                        move |_| {
                            NO_THUMB.with_borrow_mut(|n| n.insert(t.clone(), crate::host::now_ms()));
                            failed.set(true);
                        }
                    },
                }
            }
        }
    }
}

/// Quick Look, as on a Mac: Space opens the picked file and closes it again;
/// the arrow keys pick the next or previous item (a row at a time in the
/// grid), or go on to the next file while one is open; Escape and the
/// browser's Back close it. Keys typed into a field are its own, as are a
/// button's on the page. An iPhone sends no `contextmenu` for a long press:
/// it is made here, for whatever lists offer a menu.
const QUICK_LOOK_JS: &str = r#"
const keys = [' ', 'Escape', 'ArrowUp', 'ArrowDown', 'ArrowLeft', 'ArrowRight'];
const open = () => document.querySelector('[data-active-tab="1"] .fullview');
const own = (e) => {
  const t = e.target;
  if (!t || !t.tagName) return false;
  if (t.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(t.tagName)) return true;
  if (['AUDIO', 'VIDEO', 'SUMMARY'].includes(t.tagName)) return e.key !== 'Escape';
  return ['BUTTON', 'A'].includes(t.tagName) && (e.key === ' ' || !open());
};
const columns = () => {
  const cells = document.querySelectorAll('[data-active-tab="1"] .grid > .cell');
  if (!cells.length) return 1;
  const top = cells[0].offsetTop;
  let n = 0;
  for (const c of cells) { if (c.offsetTop !== top) break; n++; }
  return Math.max(n, 1);
};
const onKey = (e) => {
  if (e.metaKey || e.ctrlKey || e.altKey || !keys.includes(e.key) || own(e)) return;
  if (!document.body.dataset.picked) return;
  // Words being written are saved or let go of first.
  if (open()?.querySelector('.dv-edit')) return;
  if (e.key !== 'Escape') e.preventDefault();
  dioxus.send(e.key + ':' + columns());
  requestAnimationFrame(() => requestAnimationFrame(() => {
    const on = document.querySelector('[data-active-tab="1"] :is(.cell.on, .row.on)');
    if (on) on.scrollIntoView({ block: 'nearest' });
  }));
};
const onBack = () => {
  if (history.state?.driveLook) return;
  const ours = window.__driveLookGone;
  window.__driveLookGone = false;
  // Another file is open by now, or words are half written: still a step.
  if (open() && (ours || open().querySelector('.dv-edit'))) history.pushState({ ...history.state, driveLook: true }, '');
  else if (!ours) dioxus.send('Back:1');
};
// Zoomed in with two fingers, one finger moves the photo about.
const onZoom = () => document.body.toggleAttribute('data-zoomed', visualViewport.scale > 1.02);
for (const [on, name, f] of window.__driveQuickLook || []) on.removeEventListener(name, f);
const heard = [[window, 'keydown', onKey], [window, 'popstate', onBack]];
if (window.visualViewport) heard.push([visualViewport, 'resize', onZoom]);
if (/iPhone|iPad|iPod/.test(navigator.userAgent) || (navigator.platform === 'MacIntel' && navigator.maxTouchPoints > 1)) {
  let wait = 0, from = null, held = false;
  const let_go = () => clearTimeout(wait);
  const down = (e) => {
    let_go();
    held = false;
    const at = e.touches[0];
    const cell = at.target.closest?.('[role="option"]');
    if (e.touches.length > 1 || !cell) return;
    // Copied: an iPhone moves the very touch it gave along with the finger.
    from = { clientX: at.clientX, clientY: at.clientY };
    wait = setTimeout(() => {
      held = true;
      const { clientX, clientY } = from;
      cell.dispatchEvent(new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX, clientY }));
    }, 500);
  };
  const move = (e) => {
    const at = e.touches[0];
    if (from && Math.hypot(at.clientX - from.clientX, at.clientY - from.clientY) > 10) let_go();
  };
  // The finger that asked for the menu does not also press the file.
  const up = (e) => { let_go(); if (held) e.preventDefault(); held = false; };
  heard.push([window, 'touchstart', down], [window, 'touchmove', move], [window, 'touchend', up], [window, 'touchcancel', let_go]);
}
window.__driveQuickLook = heard;
// Only a finger on its way is just watched: the others stop what the page
// would do on its own (an arrow key scrolls it, a tap presses).
for (const [on, name, f] of heard) on.addEventListener(name, f, { passive: ['touchstart', 'touchmove'].includes(name) });
await new Promise(() => {});
"#;

/// An open file is a step in the browser's history, so that Back closes it
/// (a phone's back gesture too) and does not leave Drive.
const LOOK_OPENED_JS: &str =
    "if (!history.state?.driveLook) history.pushState({ ...history.state, driveLook: true }, '')";
/// Closed another way: that step is taken back, and is not the person's.
const LOOK_CLOSED_JS: &str =
    "if (history.state?.driveLook) { window.__driveLookGone = true; history.back() }";

/// Quick Look on the active tab.
pub fn use_quick_look(navs: crate::nav::Navs) {
    use_hook(move || {
        spawn(async move {
            let mut keys = document::eval(QUICK_LOOK_JS);
            while let Ok(k) = keys.recv::<String>().await {
                let (key, cols) = k.rsplit_once(':').unwrap_or((k.as_str(), "1"));
                quick_look_key(navs.active_now(), key, cols.parse().unwrap_or(1));
            }
        });
    });
    // The page's keys act only while something is picked.
    use_effect(move || {
        let picked = (navs.active().selected)().is_some();
        crate::host::eval(if picked {
            "document.body.dataset.picked = '1'"
        } else {
            "delete document.body.dataset.picked"
        });
    });
    let open = use_memo(move || navs.active().looking());
    use_effect(move || {
        crate::host::eval(if open() {
            LOOK_OPENED_JS
        } else {
            LOOK_CLOSED_JS
        });
    });
}

fn quick_look_key(mut nav: Nav, key: &str, columns: usize) {
    if *nav.preview.peek() {
        match key {
            "ArrowUp" | "ArrowLeft" => look::step(nav, false),
            "ArrowDown" | "ArrowRight" => look::step(nav, true),
            _ => look::close(nav),
        }
        return;
    }
    match key {
        " " => {
            let picked = nav.selected.peek().clone();
            if let Some(item) = picked {
                look::open(nav, item);
            }
        }
        "ArrowUp" | "ArrowDown" | "ArrowLeft" | "ArrowRight" => {
            let items = nav.visible.read().clone();
            let grid = nav.view.peek().is_grid(false, || false);
            let step = match key {
                "ArrowUp" | "ArrowDown" if grid => columns.max(1),
                _ => 1,
            };
            let forward = matches!(key, "ArrowDown" | "ArrowRight");
            let current = nav.selected.peek().as_ref().map(Item::key);
            if let Some(next) = step_to(&items, current.as_deref(), step, forward) {
                nav.selected.set(Some(next));
            }
        }
        _ => {}
    }
}

/// The item `step` places on from `current` (the first one when nothing
/// is picked), staying inside the list.
fn step_to(items: &[Item], current: Option<&str>, step: usize, forward: bool) -> Option<Item> {
    let last = items.len().checked_sub(1)?;
    let at = current.and_then(|c| items.iter().position(|i| i.key() == c));
    let next = match at {
        None => 0,
        Some(i) if forward => (i + step).min(last),
        Some(i) => i.saturating_sub(step),
    };
    items.get(next).cloned()
}

/// Keep bytes on the node: their hash, or why not.
async fn put_blob(bytes: &[u8]) -> Result<String, String> {
    let hash = drive_files::hash::of_bytes(bytes);
    match crate::host::request("PUT", &format!("/blobs/{hash}"), None, Some(bytes.to_vec())).await {
        Some((status, _)) if (200..300).contains(&status) => Ok(hash),
        Some((status, _)) => Err(format!("the node refused it ({status})")),
        None => Err("the node did not answer".into()),
    }
}

/// Ask the node to edit a PDF's pages: the edited file's hash and size.
#[cfg(not(feature = "mobile"))]
async fn edit_pdf(hash: &str, edits: &[drive_view::PageEdit]) -> Result<(String, u64), String> {
    let body = serde_json::to_string(edits).map_err(|e| e.to_string())?;
    let (status, bytes) = crate::host::request(
        "POST",
        &format!("/pdf/edit/{hash}"),
        Some("application/json"),
        Some(body.into_bytes()),
    )
    .await
    .ok_or("the node did not answer")?;
    if !(200..300).contains(&status) {
        let why = crate::host::text(&bytes);
        return Err(if why.is_empty() {
            status.to_string()
        } else {
            why
        });
    }
    let v: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok((s(&v, "hash"), v["size"].as_u64().unwrap_or(0)))
}

/// The version of a tree file an item stands for; empty for another file.
#[cfg_attr(feature = "mobile", allow(dead_code))] // (No editors on a phone.)
fn item_hash(item: &Item) -> String {
    match &item.src {
        Src::Tree { hash, .. } => hash.clone(),
        _ => String::new(),
    }
}

/// The edits on their way, in context for the whole app.
#[derive(Clone, Copy)]
pub struct EditsHere(Signal<crate::saves::Edits>);

pub fn use_edits_provider() -> EditsHere {
    use_context_provider(|| EditsHere(Signal::new(crate::saves::Edits::default())))
}

fn use_edits() -> EditsHere {
    use_context::<EditsHere>()
}

impl EditsHere {
    #[cfg_attr(feature = "mobile", allow(dead_code))] // (No editors on a phone.)
    fn state(self, file: &str) -> Option<Result<(), String>> {
        self.0.read().state(file)
    }

    #[cfg_attr(feature = "mobile", allow(dead_code))] // (No editors on a phone.)
    fn save(self, edit: crate::saves::Edit, files: Doc, reg: Doc) {
        let mut all = self.0;
        let file = edit.file.clone();
        if all.with_mut(|e| e.add(edit)) {
            self.send(file, files, reg);
        }
    }

    fn again(self, file: &str, files: Doc, reg: Doc) {
        let mut all = self.0;
        if all.with_mut(|e| e.start(file)) {
            self.send(file.to_string(), files, reg);
        }
    }

    /// Send `file`'s edits one after another. The app's own task: it goes on
    /// when the preview it came from is closed.
    fn send(self, file: String, files: Doc, reg: Doc) {
        let mut all = self.0;
        drive_dioxus::env::set_unfinished("edits", true);
        drive_dioxus::auth::spawn_forever(async move {
            loop {
                // (On its own line: the look at the list ends before the wait.)
                let next = all.peek().first(&file);
                let Some(edit) = next else {
                    break;
                };
                match put_blob(&edit.bytes).await {
                    Ok(hash) => {
                        let size = edit.bytes.len() as u64;
                        put_version(&files, &reg, &file, &hash, size, &edit.base);
                        all.with_mut(|e| e.sent(&file));
                    }
                    Err(why) => {
                        if !all.with_mut(|e| e.refused(&file, why)) {
                            break;
                        }
                    }
                }
            }
            drive_dioxus::env::set_unfinished("edits", all.peek().any());
        });
    }
}

/// A new version of a tree file, made here from `base`: point its entry at
/// `hash`.
fn put_version(files: &Doc, reg: &Doc, file: &str, hash: &str, size: u64, base: &str) {
    let Some(id) = tree::parse_id(file) else {
        return;
    };
    let names = crate::saves::names(&reg.peek());
    files.edit(|d| {
        let new = drive_files::conflicts::Content { hash, size };
        let by = crate::saves::writer(d);
        let _ = crate::saves::new_version(d, id, new, base, &by, &names);
    });
    reg.edit(|d| {
        let _ = space::set_held(d, "node", hash, Some("stored"));
    });
}

/// Whether an edit did not reach the Drive.
pub fn any_not_saved(edits: EditsHere) -> bool {
    !edits.0.read().not_saved().is_empty()
}

/// Edits that did not reach the Drive, wherever the app is by now.
#[component]
pub fn NotSaved() -> Element {
    let left = use_edits().0.read().not_saved();
    rsx! {
        for (space, file, name) in left {
            NotSavedOne { key: "{file}", space, file, name }
        }
    }
}

#[component]
fn NotSavedOne(space: String, file: String, name: String) -> Element {
    let edits = use_edits();
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    rsx! {
        div { class: "uploads",
            div { class: "upmid",
                span { class: "upline", "Not saved: {name}" }
            }
            button {
                class: "primary",
                onclick: move |_| edits.again(&file, files.clone(), reg.clone()),
                "Try again"
            }
        }
    }
}

/// The picked file, full screen, in the system's Quick Look (a web view has
/// no viewers of Drive's: they are for a page).
#[cfg(feature = "mobile")]
#[component]
pub fn Preview(space: String) -> Element {
    let nav = use_nav();
    let key = (nav.selected)()
        .filter(|i| (nav.preview)() && look::lookable(i))
        .map(|i| i.key());
    rsx! {
        // Another file is another look: it is fetched as it comes.
        for key in key {
            SystemLook { key: "{key}", space: space.clone() }
        }
    }
}

/// The file is fetched, shown, and the tab goes back to what it was; a file
/// that cannot be had is said so, with the way back.
#[cfg(feature = "mobile")]
#[component]
fn SystemLook(space: String) -> Element {
    let mut nav = use_nav();
    let mut why = use_signal(|| None::<String>);
    let item = (nav.selected)();
    let name = item.as_ref().map(|i| i.name.clone()).unwrap_or_default();
    let opening = name.clone();
    let open = use_callback(move |()| {
        let (item, space, opening) = (item.clone(), space.clone(), opening.clone());
        why.set(None);
        spawn(async move {
            let opened = match item.as_ref().and_then(|i| file_url(i, &space)) {
                Some(url) => crate::host::preview_file(&url, &opening).await,
                None => Err("No computer that has this file is online.".to_string()),
            };
            match opened {
                Ok(()) => nav.preview.set(false),
                Err(e) => why.set(Some(e)),
            }
        });
    });
    // Once, as it opens.
    use_hook(move || open.call(()));
    rsx! {
        div { class: "fullview phone",
            button { class: "x", title: "Close", onclick: move |_| nav.preview.set(false), "✕" }
            div { class: "fvsay",
                b { "{name}" }
                if let Some(e) = why() {
                    span { "{e}" }
                    button { class: "primary", onclick: move |_| open.call(()), "Try again" }
                } else {
                    span { "Opening…" }
                }
            }
        }
    }
}

/// The element id of the open file's player, in this tab.
fn look_player_id(nav: Nav) -> String {
    format!("drive-look-{}", nav.pane.peek())
}

/// The picked file, open over the page: its viewer (or, when nothing draws
/// it or its computer is off, what it is), the files next to it, and quick
/// edits for files of the space's own tree (a new version of the file, as an
/// upload makes).
#[cfg(not(feature = "mobile"))]
#[component]
pub fn Preview(space: String) -> Element {
    let nav = use_nav();
    let shell = app_shell::ui::use_shell();
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let edits = use_edits();
    // The PDF (its key) being changed, the file saved from here, and the one
    // (its URL) being edited.
    let changing = use_signal(|| None::<String>);
    let mut saved = use_signal(|| None::<String>);
    let mut editing = use_signal(|| None::<String>);
    // (Two beside each other each have their own.)
    let editor = use_hook(|| Rc::new(format!("editor {}", crate::host::random())));
    use_effect({
        let editor = editor.clone();
        move || drive_dioxus::env::set_unfinished(&editor, editing().is_some())
    });
    use_drop(move || drive_dioxus::env::set_unfinished(&editor, false));
    // Left another way than by Save or Cancel: nothing is edited any more.
    use_effect(move || {
        if !(nav.preview)() {
            if editing.peek().is_some() {
                editing.set(None);
            }
            if saved.peek().is_some() {
                saved.set(None);
            }
        }
    });
    let item = (nav.selected)()
        .filter(|i| (nav.preview)() && look::lookable(i))
        .map(|i| look::as_of_now(i, &reg));
    let beside = item
        .as_ref()
        .map(|i| look::beside(&nav.visible.read(), &i.key()))
        .unwrap_or_default();
    look::use_ready(look::next_pictures(&beside, &space));
    let Some(item) = item else {
        return rsx! {};
    };
    let url = file_url(&item, &space);
    let file = match &item.src {
        Src::Tree { id, .. } => Some(id.clone()),
        _ => None,
    };
    let saving = file.as_ref().and_then(|f| edits.state(f));
    let said = match &saving {
        Some(Ok(())) => "Saving…".to_string(),
        Some(Err(why)) => format!("Not saved: {why}"),
        None if changing() == Some(item.key()) => "Saving…".to_string(),
        None if saved() == Some(item.key()) => "Saved".to_string(),
        None => String::new(),
    };
    // What is downloaded is the file as it is now, with what was saved here.
    let now = file
        .as_deref()
        .and_then(tree::parse_id)
        .and_then(|id| tree::entry(&files.loro(), id));
    let newest = now
        .as_ref()
        .map(|e| format!("/blobs/{}?name={}", e.hash, enc(&item.name)))
        .or_else(|| url.clone());
    let item = Item {
        size: now.map_or(item.size, |e| e.size),
        ..item
    };
    let phone = shell.form() == app_shell::ui::FormFactor::Phone;
    let kind = look::view_kind(&item);
    let shown = url.clone().filter(|_| kind.is_some());
    // While words are edited, only Save and Cancel lead out of it.
    let busy = shown.is_some() && editing() == shown;
    let many = beside.of > 1 && !busy;
    // A finger takes a picture along; elsewhere it scrolls, or plays.
    let swiped = phone && (shown.is_none() || kind == Some(drive_view::ViewKind::Image));
    let header = rsx! {
        header { class: "fvhead",
            div { class: "fvname",
                if shown.is_some() {
                    img { class: "fvicon", src: icon(&item.kind.icon), alt: "" }
                    div {
                        b { title: "{item.name}", "{item.name}" }
                        span { class: "ikind", "{look::what(&item)}" }
                    }
                }
            }
            if !said.is_empty() {
                span { class: "fvstatus", "{said}" }
            }
            if let (Some(Err(_)), Some(file)) = (&saving, &file) {
                button {
                    class: "primary",
                    onclick: {
                        let (files, reg, file) = (files.clone(), reg.clone(), file.clone());
                        move |_| edits.again(&file, files.clone(), reg.clone())
                    },
                    "Try again"
                }
            }
            if many && !phone {
                look::Steps { nav, at: beside.at, of: beside.of }
            }
            if let Some(url) = newest.clone().filter(|_| shown.is_some()) {
                if !busy {
                    look::Download { url, name: item.name.clone() }
                }
            }
            if phone {
                button {
                    class: "fvbtn",
                    title: "Details",
                    "aria-label": "Details",
                    onclick: move |_| {
                        let mut info = nav.info;
                        info.set(true);
                    },
                    IconView { icon: look::INFO, size: 22.0 }
                }
            }
            if !busy {
                button {
                    class: "fvbtn",
                    title: "Close (Esc)",
                    "aria-label": "Close",
                    onclick: move |_| look::close(nav),
                    IconView { icon: icons::X, size: 20.0 }
                }
            }
        }
    };
    let body = rsx! {
        // Another file is another page: at its top, not where the last one
        // was scrolled to.
        for key in [item.key()] {
            div { key: "{key}", class: "fvbody",
                if shown.is_some() {
                    Opened { space: space.clone(), item: item.clone(), phone, changing, saved, editing }
                } else if let Some(url) = url.clone() {
                    look::AsItIs { space: space.clone(), item: item.clone(), url }
                } else {
                    look::Away { space: space.clone(), item: item.clone(), reg: reg.clone() }
                }
            }
        }
    };
    rsx! {
        div {
            class: if phone { "fullview phone" } else { "fullview" },
            role: "dialog",
            "aria-label": "{item.name}",
            tabindex: "-1",
            onmounted: move |e: MountedEvent| async move {
                let _ = e.data().set_focus(true).await;
            },
            onkeydown: move |e: KeyboardEvent| {
                if busy {
                    return;
                }
                match e.key().to_string().as_str() {
                    "Escape" => look::close(nav),
                    // A page hears these on its own (QUICK_LOOK_JS).
                    "ArrowLeft" if cfg!(not(target_arch = "wasm32")) => look::step(nav, false),
                    "ArrowRight" if cfg!(not(target_arch = "wasm32")) => look::step(nav, true),
                    _ => {}
                }
            },
            if phone {
                crate::mobile::QuickLookSwipe { nav, {header} }
            } else {
                {header}
            }
            if swiped {
                crate::mobile::QuickLookSwipe { nav, picture: true, {body} }
            } else {
                {body}
            }
            if many && phone {
                look::Steps { nav, at: beside.at, of: beside.of }
            }
        }
    }
}

/// A file in its viewer, and what is saved from it. One of these is one
/// opening of one file: an edit is made from the version that was opened,
/// or the one saved from here last.
#[cfg(not(feature = "mobile"))]
#[component]
fn Opened(
    space: String,
    item: Item,
    phone: bool,
    changing: Signal<Option<String>>,
    saved: Signal<Option<String>>,
    editing: Signal<Option<String>>,
) -> Element {
    let nav = use_nav();
    let shell = app_shell::ui::use_shell();
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let edits = use_edits();
    let mut made_from = use_signal(|| item_hash(&item));
    // As it was opened (an edit saved from here is on the screen already),
    // then what an edited PDF came to.
    let mut shown = use_signal(|| item.clone());
    let item = shown();
    let file = match &item.src {
        Src::Tree { id, .. } if !phone => Some(id.clone()),
        _ => None,
    };
    // Opened again while an edit of it is on its way: this is the version
    // before that one, and nothing is made from it. Then the newest is here.
    let waits = {
        let (file, me) = (file.clone(), item.key());
        move || {
            file.as_ref().is_some_and(|f| edits.state(f).is_some())
                || changing.read().as_ref() == Some(&me)
        }
    };
    let mut held = use_signal(waits.clone());
    use_effect({
        let (files, file) = (files.clone(), file.clone());
        move || {
            if !held() || waits() {
                return;
            }
            let id = file.as_deref().and_then(tree::parse_id);
            if let Some(e) = id.and_then(|id| tree::entry(&files.peek(), id)) {
                shown.with_mut(|item| {
                    item.size = e.size;
                    if let Src::Tree { hash, .. } = &mut item.src {
                        hash.clone_from(&e.hash);
                    }
                });
                made_from.set(e.hash);
            }
            held.set(false);
        }
    });
    let Some(url) = file_url(&item, &space) else {
        return rsx! {};
    };
    let file = file.filter(|_| !held());
    let on_save = file.clone().map(|file| {
        let (files, reg, space, item) = (files.clone(), reg.clone(), space.clone(), item.clone());
        EventHandler::new(move |bytes: Vec<u8>| {
            let base = made_from.replace(drive_files::hash::of_bytes(&bytes));
            let edit = crate::saves::Edit {
                space: space.clone(),
                file: file.clone(),
                name: item.name.clone(),
                bytes,
                base,
            };
            saved.set(Some(item.key()));
            edits.save(edit, files.clone(), reg.clone());
        })
    });
    let on_pdf_edit = file.map(|file| {
        let (files, reg, item) = (files.clone(), reg.clone(), item.clone());
        EventHandler::new(move |pages: Vec<drive_view::PageEdit>| {
            let (files, reg, file, mut item) =
                (files.clone(), reg.clone(), file.clone(), item.clone());
            let base = made_from();
            let me = item.key();
            changing.set(Some(me.clone()));
            let pages_of = format!("pages {me}");
            drive_dioxus::env::set_unfinished(&pages_of, true);
            // (To its end, also when the file is closed meanwhile.)
            drive_dioxus::auth::spawn_forever(async move {
                let name = item.name.clone();
                let said = match edit_pdf(&base, &pages).await {
                    Ok((hash, size)) => {
                        put_version(&files, &reg, &file, &hash, size, &base);
                        item.size = size;
                        item.src = Src::Tree {
                            id: file,
                            hash: hash.clone(),
                        };
                        if let Ok(mut from) = made_from.try_write() {
                            *from = hash;
                        }
                        let open = shown.try_write().map(|mut s| *s = item.clone()).is_ok();
                        if open {
                            let mut picked = nav.selected;
                            picked.set(Some(item));
                        }
                        format!("Saved {name}")
                    }
                    Err(e) => format!("{name} was not changed: {e}"),
                };
                // (The next PDF can be the one being changed by now.)
                let mine = changing.try_peek().is_ok_and(|c| c.as_ref() == Some(&me));
                if mine {
                    changing.set(None);
                }
                drive_dioxus::env::set_unfinished(&pages_of, false);
                shell.toast(said);
            });
        })
    });
    rsx! {
        drive_view::Viewer {
            key: "{url}",
            kind: item.kind.id.clone(),
            parent: item.kind.parent.clone(),
            name: item.name.clone(),
            url: url.clone(),
            size: item.size,
            bearer: drive_dioxus::auth::bearer(),
            on_save,
            on_pdf_edit,
            peaks: sidecar_url(&item, &space, drive_sidecars::Kind::Peaks),
            poster: sidecar_url(&item, &space, drive_sidecars::Kind::Thumb1024),
            on_editing: Some(EventHandler::new(move |on: bool| editing.set(on.then(|| url.clone())))),
            player: Some(look_player_id(nav)),
        }
    }
}

#[component]
pub fn Row(k: String, v: String) -> Element {
    rsx! {
        div { class: "irow",
            span { class: "ik", "{k}" }
            span { class: "iv", "{v}" }
        }
    }
}

/// Every copy the node knows of a file with this content (`None`: it did not
/// say).
pub async fn copies_of(space: &str, sampled: &str, size: u64) -> Option<Vec<Value>> {
    get(format!(
        "/copies?space={}&sampled={}&size={size}",
        enc(space),
        enc(sampled)
    ))
    .await?["copies"]
        .as_array()
        .cloned()
}

/// Where a file's copies are, in words, from the computer each is on (the
/// file's own first): `On Studio PC, 2 more computers`.
fn copies_words(on: &[String]) -> String {
    let mut computers: Vec<&String> = Vec::new();
    for name in on {
        if !computers.contains(&name) {
            computers.push(name);
        }
    }
    match computers.as_slice() {
        [] => String::new(),
        [one] if on.len() > 1 => format!("{} on {one}", on.len()),
        [one] => format!("Only on {one}"),
        [one, other] => format!("On {one} and {other}"),
        [one, more @ ..] => format!("On {one}, {} more computers", more.len()),
    }
}

/// Where an indexed file's copies are: every location holding the same
/// content; each place, and the content's own number, under More.
#[component]
fn IndexCopies(space: String, sampled: String, size: u64, item: Item) -> Element {
    let key = sampled.clone();
    let rows = use_resource(use_reactive!(|(space, key, size)| async move {
        copies_of(&space, &key, size).await
    }));
    let copies = match rows() {
        None => return rsx! { Row { k: "Copies", v: "Counting…" } },
        Some(None) => return rsx! { Row { k: "Copies", v: "Could not be counted" } },
        Some(Some(copies)) => copies,
    };
    // This one first.
    let here = |c: &Value| matches!(&item.src, Src::Index { location, path, .. } if *location == s(c, "location") && *path == s(c, "path"));
    let (mut all, others): (Vec<&Value>, Vec<&Value>) = copies.iter().partition(|c| here(c));
    all.extend(others);
    let on: Vec<String> = all
        .iter()
        .map(|c| match s(c, "device_name") {
            name if name.is_empty() => s(c, "location_name"),
            name => name,
        })
        .collect();
    rsx! {
        if !on.is_empty() {
            Row { k: "Copies", v: copies_words(&on) }
        }
        details { class: "imore",
            summary { "More" }
            for (i , c) in all.iter().enumerate() {
                div { key: "{i}", class: "copy",
                    span { class: if c["online"] == true { "dot on" } else { "dot" } }
                    div { class: "cmain",
                        b { "{s(c, \"device_name\")} · {s(c, \"location_name\")}" }
                        span { title: "{s(c, \"path\")}", "{s(c, \"path\")}" }
                    }
                    if !s(c, "site").is_empty() {
                        span { class: "chip", "{s(c, \"site\")}" }
                    }
                }
            }
            Row { k: "Content", v: sampled.chars().take(12).collect::<String>() }
        }
    }
}

/// Where a Drive file's copies are; each holder under More.
#[component]
fn TreeCopies(reg: Doc, hash: String, up: Vec<String>) -> Element {
    let r = reg.loro();
    let devices = space::devices(&r);
    let storages = space::storages(&r);
    let name_of = |who: &str| -> String {
        if who == "node" {
            return "the server".into();
        }
        devices
            .iter()
            .find(|d| d.id == who)
            .map(|d| d.name.clone())
            .or_else(|| {
                storages
                    .iter()
                    .find(|s| s.id == who)
                    .map(|s| s.name.clone())
            })
            .unwrap_or_else(|| "another computer".into())
    };
    let holders: Vec<(bool, String)> = space::holders(&r, &hash)
        .iter()
        .map(|(who, _)| {
            // A disk or a bucket is there while the computer it is on is.
            let on = who == "node" || up.contains(&look::runner(&r, who));
            (on, name_of(who))
        })
        .collect();
    let on: Vec<String> = holders.iter().map(|(_, name)| name.clone()).collect();
    if on.is_empty() {
        return rsx! {};
    }
    rsx! {
        Row { k: "Copies", v: copies_words(&on) }
        details { class: "imore",
            summary { "More" }
            for (i , (here , name)) in holders.iter().enumerate() {
                div { key: "{i}", class: "copy",
                    span { class: if *here { "dot on" } else { "dot" } }
                    div { class: "cmain",
                        b { "{name}" }
                    }
                }
            }
            Row { k: "Content", v: hash.chars().take(12).collect::<String>() }
        }
    }
}

/// The computers that always keep a Drive file, even when short of room.
#[component]
fn KeepOn(reg: Doc, id: String, devices: Vec<space::Device>) -> Element {
    let r = reg.loro();
    if devices.is_empty() {
        return rsx! {};
    }
    rsx! {
        section { class: "isec",
            h4 { "Keep offline on" }
            for d in devices.iter() {
                {
                    let on = space::pins(&r, &d.id).contains(&id);
                    let (reg, dev, file) = (reg.clone(), d.id.clone(), id.clone());
                    rsx! {
                        label { key: "{d.id}", class: "pin",
                            input {
                                r#type: "checkbox",
                                checked: on,
                                onchange: move |e: FormEvent| {
                                    let v = e.checked();
                                    reg.edit(|doc| {
                                        let _ = space::set_pin(doc, &dev, &file, v);
                                    });
                                },
                            }
                            img { class: "sicon", src: icon(device_icon(d)), alt: "" }
                            span { "{d.name}" }
                        }
                    }
                }
            }
        }
    }
}

/// An item's comments. `player`: the element its sound or video plays in, so
/// a note can be pinned to a moment (and a moment played back).
#[component]
fn ItemComments(space: String, item: Item, player: Option<String>) -> Element {
    let (target, version) = match &item.src {
        Src::Tree { id, hash } => (
            drive_spine::comments::Target::File(id.clone()),
            hash.clone(),
        ),
        Src::Index {
            location,
            path,
            sampled,
        } => (
            drive_spine::comments::Target::Indexed {
                location: location.clone(),
                path: path.clone(),
            },
            sampled.clone(),
        ),
        Src::Doc { id, .. } => (
            drive_spine::comments::Target::Doc(id.clone()),
            String::new(),
        ),
        // A browsed file has no lasting place to pin comments to.
        Src::Browse { .. } | Src::Logical { .. } => return rsx! {},
    };
    rsx! {
        section { class: "isec",
            crate::links::ItemNotes { key: "{item.key()}", space, item: item.clone(), target, version, player }
        }
    }
}

/// A player element id no other mounted player has.
fn review_player_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("drive-review-player-{n}")
}

#[cfg(test)]
mod tests {
    use super::{
        SignIn, Speaks, copies_words, needs_update, review_player_id, safe_href, sign_in_words,
        speaks_of, steps_to,
    };

    #[test]
    fn a_signed_out_computer_says_since_when_and_what_to_do() {
        // Noon, so it is that day in most time zones.
        let at = 1_798_891_200_000;
        assert_eq!(
            sign_in_words(SignIn::Ended(at)),
            "Signed out since Jan 2, 2027: run drive sign-in on it"
        );
        assert_eq!(
            sign_in_words(SignIn::Ending(at)),
            "Sign-in ends Jan 2, 2027 and is not renewed yet"
        );
    }

    #[test]
    fn copies_are_told_by_their_computers() {
        let words =
            |on: &[&str]| copies_words(&on.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(words(&["Studio PC"]), "Only on Studio PC");
        assert_eq!(words(&["Studio PC", "Studio PC"]), "2 on Studio PC");
        assert_eq!(
            words(&["Studio PC", "Home Server", "Studio PC"]),
            "On Studio PC and Home Server"
        );
        assert_eq!(
            words(&["Studio PC", "Home Server", "Laptop"]),
            "On Studio PC, 2 more computers"
        );
    }

    #[test]
    fn where_it_is_reads_as_steps() {
        assert_eq!(
            steps_to("Studio PC · Samples · /Drums/Kicks"),
            "Studio PC › Samples › Drums › Kicks"
        );
        assert_eq!(steps_to("Studio PC · Samples · /"), "Studio PC › Samples");
        assert_eq!(steps_to("Drive · /"), "Drive");
        assert_eq!(steps_to("on Studio PC · Songs"), "Studio PC › Songs");
        assert_eq!(steps_to(""), "");
    }

    #[test]
    fn an_older_device_or_one_lacking_a_capability_wants_updating() {
        let all: std::collections::HashMap<String, Speaks> = [
            serde_json::json!({ "device": "nas", "agent": true }),
            serde_json::json!({ "device": "mac", "protocol": 4, "capabilities": ["browse", "provide"], "build": "26.12.1" }),
            serde_json::json!({ "device": "pc", "protocol": 4, "capabilities": ["provide"] }),
            serde_json::json!({ "focus": "x" }),
        ]
        .iter()
        .filter_map(speaks_of)
        .collect();
        assert_eq!(all.len(), 3, "a browser's presence is no device");
        assert_eq!(all["mac"].build.as_deref(), Some("26.12.1"));
        assert_eq!(all["pc"].build, None);
        assert_eq!(
            needs_update(&all, "nas", None).as_deref(),
            Some("it speaks protocol 3, other computers here 4")
        );
        // A version-3 agent's capabilities are unknown: only its version counts.
        assert!(needs_update(&all, "nas", Some("browse")).is_some());
        assert_eq!(needs_update(&all, "mac", Some("browse")), None);
        assert_eq!(
            needs_update(&all, "pc", Some("browse")).as_deref(),
            Some("its Drive cannot browse yet")
        );
        assert_eq!(needs_update(&all, "pc", None), None);
        assert_eq!(needs_update(&all, "gone", None), None, "not connected");
        // Alone in the space: nothing to be older than.
        let alone: std::collections::HashMap<_, _> =
            [("nas".to_string(), all["nas"].clone())].into();
        assert_eq!(needs_update(&alone, "nas", None), None);
    }

    #[test]
    fn each_review_player_gets_its_own_id() {
        assert_ne!(review_player_id(), review_player_id());
    }

    #[test]
    fn safe_href_keeps_web_and_local_links_only() {
        for ok in [
            "https://a.example/x",
            "http://a.example",
            "/notes/1",
            " /x ",
        ] {
            assert_eq!(safe_href(ok.into()).as_deref(), Some(ok.trim()));
        }
        for bad in [
            "javascript:alert(1)",
            " JavaScript:alert(1)",
            "data:text/html,<script>",
            "//evil.example",
            "vbscript:x",
            "",
        ] {
            assert_eq!(safe_href(bad.into()), None, "{bad}");
        }
    }
}
