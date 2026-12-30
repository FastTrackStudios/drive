//! A folder that a computer also has as a plain folder on its disk (a
//! working copy, docs/working-copies.md): whose it is, where on that disk,
//! and how it stands, live: whether everything changed in it is anywhere
//! else yet.

use app_shell::ui::{FormFactor, use_shell};
use dioxus::prelude::*;
use drive_dioxus::{Doc, use_doc};
use drive_files::projects::Part;
use drive_files::standing::{self, Around, Status};
use drive_files::versions::{self, Two};
use drive_files::working::{self, WorkingCopy};
use drive_files::{files_doc, space, space_doc, tree};
use loro::{LoroDoc, TreeID};
use serde_json::Value;

use crate::browser::{Row, date, human, online};
use crate::host;

/// A folder or file, as the working copy it is in has it.
#[derive(Clone, Debug, PartialEq)]
pub struct OnDisk {
    pub copy: WorkingCopy,
    /// The name of the device whose disk it is on.
    pub device: String,
    /// Its path on that disk.
    pub real: String,
    /// Its path from the working copy's folder (empty: that folder).
    pub rel: String,
}

/// An entry of the Drive tree on the disk of the device whose working copy
/// it is in, if it is in one.
pub fn of_entry(files: &LoroDoc, registry: &LoroDoc, id: TreeID) -> Option<OnDisk> {
    let copies = working::working_copies(registry);
    if copies.is_empty() || tree::in_trash(files, id) {
        return None;
    }
    let mut names = Vec::new();
    let mut at = id;
    loop {
        let key = tree::id_string(at);
        if let Some(copy) = copies.iter().find(|w| w.root == key) {
            names.reverse();
            return on_disk(registry, copy, &names.join("/"));
        }
        names.push(tree::entry(files, at)?.name);
        at = tree::parent_of(files, at)?;
    }
}

/// The same for a folder or file of a device's location.
pub fn of_place(registry: &LoroDoc, location: &str, path: &str) -> Option<OnDisk> {
    let path = path.trim_matches('/');
    working::working_copies(registry)
        .iter()
        .filter(|w| w.location == location)
        .find_map(|w| on_disk(registry, w, below(&w.sub, path)?))
}

/// The same for a part of a project of this space.
fn of_part(files: &LoroDoc, registry: &LoroDoc, part: &Part) -> Option<OnDisk> {
    if !part.in_tree() {
        return of_place(registry, &part.location, &part.path);
    }
    let folder = tree::resolve(files, &part.path)??;
    of_entry(files, registry, folder.id)
}

/// `path` from `folder` on; `None` when it is not in it.
fn below<'a>(folder: &str, path: &'a str) -> Option<&'a str> {
    if folder.is_empty() || folder == path {
        return Some(&path[folder.len()..]);
    }
    path.strip_prefix(folder)?.strip_prefix('/')
}

/// The Drive folder of the working copy it is in.
fn root_of(d: &OnDisk) -> Option<TreeID> {
    tree::parse_id(&d.copy.root)
}

/// The Drive folder it is.
fn folder_of(files: &LoroDoc, d: &OnDisk) -> Option<TreeID> {
    let mut names = d.rel.split('/').filter(|name| !name.is_empty());
    names.try_fold(root_of(d)?, |folder, name| {
        tree::lookup(files, Some(folder), name).map(|e| e.id)
    })
}

fn on_disk(registry: &LoroDoc, copy: &WorkingCopy, rel: &str) -> Option<OnDisk> {
    let location = space::locations(registry)
        .into_iter()
        .find(|l| l.id == copy.location)?;
    let mut real = location.path.trim_end_matches('/').to_string();
    for part in [copy.sub.as_str(), rel] {
        if !part.is_empty() {
            real.push('/');
            real.push_str(part);
        }
    }
    let device = space::devices(registry)
        .into_iter()
        .find(|d| d.id == copy.device)
        .map_or_else(|| "a device that is gone".into(), |d| d.name);
    Some(OnDisk {
        copy: copy.clone(),
        device,
        real,
        rel: rel.to_string(),
    })
}

// ── How it stands ───────────────────────────────────────────────────────

/// How a device or its working copy stands, in one line.
#[derive(Clone, Debug, PartialEq)]
pub struct Stands {
    pub text: String,
    /// It wants a person, or that device back.
    pub warn: bool,
}

impl Stands {
    /// Its class, beside `others`.
    pub fn class(&self, others: &str) -> String {
        let warn = if self.warn { " warn" } else { "" };
        format!("{others} stands{warn}")
    }
}

/// `None`: nothing is known that the online dot does not say.
fn stands(status: Option<Status>, around: &Around) -> Option<Stands> {
    if status.is_none() && around.gone.as_deref().unwrap_or_default().is_empty() {
        return None;
    }
    let status = status.unwrap_or_default();
    let waits = status.sending.failed > 0 || (around.gone.is_some() && status.sending.files > 0);
    let asks = around.conflicts > 0 || status.held_back.count() > 0;
    let warn = waits || asks || status.no_room > 0 || status.error.is_some();
    Some(Stands {
        text: standing::line(&status, around, human),
        warn,
    })
}

/// What is known of `device` beside its [`Status`]: from its presence
/// (`agents`: the ones there now), or when it was last seen.
fn around(registry: &LoroDoc, agents: &[Value], device: &str, now: i64) -> Around {
    // After a new connection the one before can still be there for a moment.
    let checked = |a: &Value| a["working"]["checked"].as_i64().unwrap_or_default();
    let agent = agents
        .iter()
        .filter(|a| a["device"] == device)
        .max_by_key(|a| checked(a));
    let Some(agent) = agent else {
        let seen = space::last_seen(registry).get(device).copied();
        return Around {
            gone: Some(seen.map_or_else(String::new, |at| when(at, now))),
            ..Around::default()
        };
    };
    Around {
        checked: Some(checked(agent)).filter(|at| *at > 0).map(|at| now - at),
        changed: agent["working"]["changed"] == true,
        ..Around::default()
    }
}

/// The clock on the same day, else the date.
fn when(at: i64, now: i64) -> String {
    let day = |ms: i64| host::date_parts(ms as f64);
    if day(at) != day(now) {
        return date(at);
    }
    match host::clock(at as f64) {
        Some((h, m)) => format!("{h:02}:{m:02}"),
        None => standing::ago(now - at).unwrap_or_else(|| "just now".into()),
    }
}

/// [`around`], live, with the files there are two versions of.
fn around_now(reg: &Doc, device: &str, two: &[Two]) -> Around {
    let agents: Vec<Value> = reg.others().into_iter().map(|p| p.data).collect();
    Around {
        conflicts: versions::files(two),
        ..around(&reg.loro(), &agents, device, host::now_ms() as i64)
    }
}

/// How the working copy a folder is in stands (`None`: not known).
fn copy_stands(reg: &Doc, copy: &WorkingCopy, two: &[Two]) -> Option<Stands> {
    let status = standing::of(&reg.loro(), copy);
    stands(status, &around_now(reg, &copy.device, two))
}

/// Where to look for files there are two versions of.
#[derive(Clone, PartialEq)]
enum Look {
    /// In these folders and everything in them.
    Under(Vec<TreeID>),
    /// In this folder alone (`None`: the top).
    In(Option<TreeID>),
}

impl Look {
    fn find(&self, files: &LoroDoc) -> Vec<Two> {
        match self {
            Look::Under(folders) => {
                let two = folders.iter().flat_map(|f| versions::under(files, *f));
                two.collect()
            }
            Look::In(Some(folder)) if tree::in_trash(files, *folder) => Vec::new(),
            Look::In(folder) => versions::in_folder(files, *folder),
        }
    }
}

/// What `look` finds, looked for again only when the tree changes.
fn use_two(files: &Doc, look: Look) -> Memo<Vec<Two>> {
    let files = files.clone();
    use_memo(use_reactive!(|(files, look)| look.find(&files.loro())))
}

/// For a folder that is shown: the whole working copy it is in, or it alone.
fn look_at(folder: Option<TreeID>, on_disk: Option<&OnDisk>) -> Look {
    let root = on_disk.and_then(root_of);
    root.map_or(Look::In(folder), |root| Look::Under(vec![root]))
}

/// Those of `two`, found so, that are in the folder that is shown, by their
/// paths from it.
fn in_folder(two: &[Two], on_disk: Option<&OnDisk>) -> Vec<Two> {
    let folder = on_disk.map_or("", |d| d.rel.as_str());
    let from_here = |t: &Two| {
        let at = below(folder, &t.at)?.to_string();
        Some(Two { at, ..t.clone() })
    };
    two.iter().filter_map(from_here).collect()
}

/// Whether all there is to say of a working copy that is there now is on the
/// cards under a folder's head: what was held back, and the files with two
/// versions, `here` of them.
fn only_asks(status: &Status, around: &Around, here: usize) -> bool {
    let asked = here > 0 || status.held_back.count() > 0;
    let else_quiet = status.sending.files == 0 && status.error.is_none();
    asked && else_quiet && around.gone.is_none() && around.conflicts == here
}

/// Under a folder's head: how the working copy it is in stands, and what
/// waits for a person ([`crate::settle`]).
#[component]
pub fn FolderState(files: Doc, reg: Doc, folder: Option<TreeID>) -> Element {
    let on_disk = folder.and_then(|f| of_entry(&files.loro(), &reg.loro(), f));
    let two = use_two(&files, look_at(folder, on_disk.as_ref()));
    let here = in_folder(&two.read(), on_disk.as_ref());
    // What the cards below ask of a person is not said twice.
    let line = on_disk
        .as_ref()
        .filter(|d| {
            let status = standing::of(&reg.loro(), &d.copy).unwrap_or_default();
            let around = around_now(&reg, &d.copy.device, &two.read());
            !only_asks(&status, &around, versions::files(&here))
        })
        .and_then(|d| copy_stands(&reg, &d.copy, &two.read()));
    rsx! {
        if let Some(line) = line {
            p { class: line.class("status"), "{line.text}" }
        }
        if let Some(on_disk) = on_disk {
            crate::settle::HeldBack { reg: reg.clone(), on_disk }
        }
        crate::settle::Conflicts { files, reg, two: here }
    }
}

/// The same under the head of a folder of a device's location.
#[component]
pub fn PlaceState(space: String, location: String, path: String) -> Element {
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let folder = of_place(&reg.loro(), &location, &path);
    let folder = folder.and_then(|d| folder_of(&files.loro(), &d));
    rsx! {
        if folder.is_some() {
            FolderState { files, reg, folder }
        }
    }
}

/// How a device stands altogether, under its row.
#[component]
pub fn DeviceState(files: Doc, reg: Doc, device: String) -> Element {
    let r = reg.loro();
    let roots = working::working_copies(&r)
        .into_iter()
        .filter(|w| w.device == device)
        .filter_map(|w| tree::parse_id(&w.root));
    let two = use_two(&files, Look::Under(roots.collect()));
    let around = around_now(&reg, &device, &two.read());
    // That it is off, and since when, is said beside its name.
    let line = stands(standing::of_device(&r, &device), &around)
        .filter(|line| line.warn || around.gone.is_none());
    rsx! {
        if let Some(line) = line {
            span { class: line.class("pgunder"), "{line.text}" }
        }
    }
}

/// The inspector's row for a file or folder that is on a computer's disk.
#[component]
pub fn OnDiskRow(space: String, id: String) -> Element {
    let files = use_doc(files_doc(&space));
    let reg = use_doc(space_doc(&space));
    let on_disk = tree::parse_id(&id).and_then(|id| of_entry(&files.loro(), &reg.loro(), id));
    rsx! {
        if let Some(d) = on_disk {
            Row { k: "On disk", v: "{d.device} · {d.real}" }
        }
    }
}

/// A project part's name, and `at`, where it is; of a part in a working
/// copy, how that stands. `part`: none for one in another org.
#[component]
pub fn PartState(
    files: Doc,
    reg: Doc,
    label: String,
    part: Option<Part>,
    at: String,
    live: Option<bool>,
) -> Element {
    let r = reg.loro();
    let on_disk = part.and_then(|p| of_part(&files.loro(), &r, &p));
    let root = on_disk.as_ref().and_then(root_of);
    let two = use_two(&files, Look::Under(root.into_iter().collect()));
    let line = on_disk.as_ref().and_then(|d| {
        let line = copy_stands(&reg, &d.copy, &two.read())?;
        Some((format!("{} · {}", d.device, line.text), line.class("s1")))
    });
    let phone = use_shell().form() == FormFactor::Phone;
    let live = match &on_disk {
        Some(d) => Some(online(&reg).contains(&d.copy.device)),
        None => live,
    };
    rsx! {
        span { class: "pmain",
            b { "{label}" }
            if let Some((text, class)) = line {
                span { class: "{class}", title: "{at}", "{text}" }
            } else {
                span { class: "s1", "{at}" }
            }
        }
        // On a phone, that it is on is said over them all.
        if let Some(live) = live.filter(|on| !phone || !on) {
            span { class: "reach",
                span { class: if live { "dot on" } else { "dot" } }
                if live { "On" } else { "Off" }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drive_files::standing::Sending;
    use serde_json::json;

    /// 2026-12-29, noon.
    const NOON: i64 = 1_798_545_600_000;
    const HOUR: i64 = 3_600_000;

    fn copy_of(root: TreeID) -> WorkingCopy {
        WorkingCopy {
            root: tree::id_string(root),
            device: "ws".into(),
            location: "loc".into(),
            sub: "Songs".into(),
            added: 7,
        }
    }

    /// The Drive's Studio/Songs/Demo/mix.wav, `Songs` being a working copy
    /// on Studio PC: the tree, the registry, and `Songs`.
    fn world() -> (LoroDoc, LoroDoc, TreeID) {
        let (files, registry) = (LoroDoc::new(), LoroDoc::new());
        let studio = tree::mkdir(&files, None, "Studio").unwrap();
        let songs = tree::mkdir(&files, Some(studio), "Songs").unwrap();
        let demo = tree::mkdir(&files, Some(songs), "Demo").unwrap();
        tree::create_file(&files, Some(demo), "mix.wav").unwrap();
        let device = space::Device {
            id: "ws".into(),
            name: "Studio PC".into(),
            kind: "desktop".into(),
            os: "linux".into(),
            roles: Vec::new(),
            approved_by: String::new(),
            added: 1,
        };
        space::add_device(&registry, &device).unwrap();
        let location = space::Location {
            id: "loc".into(),
            name: "Music".into(),
            device: "ws".into(),
            path: "/home/me/Music/".into(),
            volume: "/".into(),
            storage: String::new(),
            mirror_of: String::new(),
            index: String::new(),
            files: 0,
            bytes: 0,
            built: 0,
        };
        space::add_location(&registry, &location).unwrap();
        working::bind(&registry, &copy_of(songs)).unwrap();
        (files, registry, songs)
    }

    fn at(files: &LoroDoc, path: &str) -> TreeID {
        tree::resolve(files, path).unwrap().unwrap().id
    }

    #[test]
    fn what_a_card_asks_is_not_said_a_second_time() {
        let there = |conflicts| Around {
            conflicts,
            ..Around::default()
        };
        let quiet = Status::default();
        assert!(only_asks(&quiet, &there(1), 1));
        // Nothing asked; one more file, in another folder of the copy.
        assert!(!only_asks(&quiet, &there(0), 0));
        assert!(!only_asks(&quiet, &there(2), 1));
        // More to know than what is asked.
        let sending = Status {
            sending: Sending {
                files: 1,
                bytes: 10,
                failed: 0,
            },
            ..Status::default()
        };
        assert!(!only_asks(&sending, &there(1), 1));
        let gone = Around {
            gone: Some("14:02".into()),
            ..there(1)
        };
        assert!(!only_asks(&quiet, &gone, 1));
    }

    #[test]
    fn what_is_in_a_working_copy_says_whose_and_where_on_its_disk() {
        let (files, registry, songs) = world();
        let mix = of_entry(&files, &registry, at(&files, "Studio/Songs/Demo/mix.wav")).unwrap();
        assert_eq!(mix.device, "Studio PC");
        assert_eq!(mix.real, "/home/me/Music/Songs/Demo/mix.wav");
        let folder = of_entry(&files, &registry, songs).unwrap();
        assert_eq!(folder.real, "/home/me/Music/Songs");
        assert_eq!(of_entry(&files, &registry, at(&files, "Studio")), None);

        // Renamed in the Drive: the same folder on that disk.
        tree::rename(&files, songs, None, "Finished").unwrap();
        assert_eq!(of_entry(&files, &registry, songs).unwrap(), folder);
        // In the Trash it is nobody's working copy.
        tree::trash(&files, songs).unwrap();
        assert_eq!(of_entry(&files, &registry, songs), None);
    }

    #[test]
    fn a_place_on_that_disk_is_the_same_folder() {
        let (files, registry, songs) = world();
        let demo = of_place(&registry, "loc", "Songs/Demo/").unwrap();
        assert_eq!(demo.real, "/home/me/Music/Songs/Demo");
        assert_eq!(
            folder_of(&files, &demo),
            Some(at(&files, "Studio/Songs/Demo"))
        );
        let root = of_place(&registry, "loc", "Songs").unwrap();
        assert_eq!(folder_of(&files, &root), Some(songs));
        for (location, path) in [("loc", ""), ("loc", "Songs old"), ("other", "Songs")] {
            assert_eq!(of_place(&registry, location, path), None, "{path}");
        }

        let part = |location: &str, path: &str| Part {
            location: location.into(),
            path: path.into(),
            ..Part::default()
        };
        let in_drive = part(drive_files::projects::TREE, "Studio/Songs/Demo");
        for p in [part("loc", "Songs/Demo"), in_drive] {
            assert_eq!(of_part(&files, &registry, &p).as_ref(), Some(&demo));
        }
    }

    #[test]
    fn a_folder_has_the_files_to_settle_that_are_in_it() {
        let (files, registry, songs) = world();
        let demo = at(&files, "Studio/Songs/Demo");
        tree::create_file(&files, Some(demo), "mix (conflict Laptop 2026-12-29).wav").unwrap();
        let shown = |folder: Option<TreeID>| -> Vec<String> {
            let on_disk = folder.and_then(|f| of_entry(&files, &registry, f));
            let two = look_at(folder, on_disk.as_ref()).find(&files);
            let here = in_folder(&two, on_disk.as_ref());
            here.into_iter().map(|t| t.at).collect()
        };
        assert_eq!(shown(Some(songs)), ["Demo"]);
        assert_eq!(shown(Some(demo)), [""]);
        let other = tree::mkdir(&files, Some(songs), "Demo 2").unwrap();
        assert!(shown(Some(other)).is_empty());
        assert!(shown(None).is_empty());

        // In no working copy: the folder's own, but not in the Trash.
        tree::rename(&files, demo, None, "Demo").unwrap();
        assert_eq!(shown(Some(demo)), [""]);
        tree::trash(&files, demo).unwrap();
        assert!(shown(Some(demo)).is_empty());
    }

    #[test]
    fn a_device_that_is_there_says_when_it_looked_and_one_that_left_when() {
        let (_, registry, _) = world();
        let agent = |checked: i64| json!({ "device": "ws", "working": { "checked": checked, "changed": true } });
        let others = json!({ "device": "laptop" });
        let agents = [agent(NOON - 2 * HOUR), agent(NOON - HOUR), others];
        let there = around(&registry, &agents, "ws", NOON);
        assert_eq!((there.checked, there.changed), (Some(HOUR), true));
        assert_eq!(there.gone, None);
        // An agent that does not say, or has not looked yet.
        for a in [json!({ "device": "ws" }), agent(0)] {
            assert_eq!(around(&registry, &[a], "ws", NOON).checked, None);
        }

        let gone = |now| around(&registry, &[], "ws", now).gone;
        assert_eq!(gone(NOON).as_deref(), Some(""), "nobody saw it go");
        space::set_seen(&registry, "ws", NOON - 3 * HOUR).unwrap();
        assert_eq!(gone(NOON).as_deref(), Some("3 h ago"));
        assert_eq!(gone(NOON + 24 * HOUR).as_deref(), Some("Dec 29, 2026"));
    }

    #[test]
    fn a_line_is_there_when_something_is_known_and_warns_when_it_should() {
        let gone = |seen: &str| Around {
            gone: Some(seen.into()),
            ..Around::default()
        };
        let waiting = Status {
            sending: Sending {
                files: 2,
                bytes: 2048,
                failed: 0,
            },
            ..Status::default()
        };
        // An older Drive says nothing: that is not "up to date".
        assert_eq!(stands(None, &Around::default()), None);
        assert_eq!(stands(None, &gone("")), None);
        let away = stands(None, &gone("14:02")).unwrap();
        assert_eq!(away.text, "Offline · last seen 14:02");
        assert!(!away.warn);

        let level = stands(Some(Status::default()), &Around::default()).unwrap();
        assert_eq!(level.text, "Up to date · safe to shut down");
        assert_eq!(level.class("status"), "status stands");
        // Files on their way are nothing to worry about; files that left
        // with their computer are.
        let warns = |around: &Around| stands(Some(waiting.clone()), around).unwrap().warn;
        assert!(!warns(&Around::default()));
        assert!(warns(&gone("14:02")));
        let two = Around {
            conflicts: 1,
            ..Around::default()
        };
        assert!(stands(Some(Status::default()), &two).unwrap().warn);
    }
}
