//! Browsing every computer's disks, live and read-only, without indexing
//! them (docs/browse.md): each computer's volumes under it in the
//! sidebar, a volume's folders in the main area (the browser's own grid
//! or list, Quick Look, the inspector, thumbnails made by the device), and
//! "Make searchable" to make one a location ("Keep in Drive…" is
//! `crate::keep_here`).
//!
//! The browser hooks it in at a few places only (`Place::Volume`,
//! `Src::Browse`, the sidebar's device group and the inspector), so the
//! shell around it can change freely.

use app_shell::ui::{MenuItem, Shell, ToastSpec, icons, use_shell};
use dioxus::prelude::*;
use drive_dioxus::use_doc;
use drive_files::{space, space_doc};
use drive_spine as spine;
use drive_spine::kinds::Kinds;
use serde_json::Value;

use crate::browser::{
    Item, Items, Nav, Place, Src, enc, human, needs_update, s, speaking, use_nav,
};
use crate::common::{Failed, counted, number};
use crate::folder::{FolderHead, amount, as_window, open_menu};
use crate::item_menu::joined;
use crate::nav::{storage_get, storage_set};

const STYLE: Asset = asset!("/assets/browse.css");

/// Entries asked for at a time.
const PAGE: u32 = 500;

/// `/browse/{space}/{device}`.
pub(crate) fn base(space: &str, device: &str) -> String {
    format!("/browse/{}/{}", enc(space), enc(device))
}

/// A GET that also returns the JSON of an error answer (`state`, `why`).
pub async fn get_any(url: String) -> Option<(u16, Value)> {
    let (status, bytes) = crate::host::request("GET", &url, None, None).await?;
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Some((status, v))
}

/// The names of the folders in a folder on a computer's disk.
pub async fn folders_of(space: &str, device: &str, root: &str, path: &str) -> Vec<String> {
    let url = format!(
        "{}/list?root={}&path={}&limit={PAGE}",
        base(space, device),
        enc(root),
        enc(path)
    );
    let answer = get_any(url).await.map(|(_, v)| v).unwrap_or(Value::Null);
    let entries = answer["entries"].as_array().into_iter().flatten();
    entries
        .filter(|e| e["dir"] == true)
        .map(|e| s(e, "name"))
        .collect()
}

/// Where a browsed file's bytes are read (its device online), as a
/// download of its name.
pub fn file_url(space: &str, device: &str, root: &str, path: &str, name: &str) -> String {
    format!(
        "{}/file?root={}&path={}&name={}&cap=stay-home",
        base(space, device),
        enc(root),
        enc(path),
        enc(name)
    )
}

/// A browsed file's sidecar: found by content on the node (so it shows
/// while the device is off, once made), else made by the device.
pub fn sidecar_url(
    space: &str,
    device: &str,
    root: &str,
    path: &str,
    item: &Item,
    kind: drive_sidecars::Kind,
) -> String {
    format!(
        "{}/sidecar/{}?root={}&path={}&size={}&mtime={}&cap=stay-home",
        base(space, device),
        kind.as_str(),
        enc(root),
        enc(path),
        item.size,
        item.mtime
    )
}

fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_string()
    } else {
        format!("{path}/{name}")
    }
}

pub(crate) fn volume_crumbs(
    device: &str,
    root: &str,
    path: &str,
    device_name: &str,
    root_name: &str,
) -> Vec<(String, Option<Place>)> {
    let mut crumbs = vec![
        (
            device_name.to_string(),
            Some(Place::Computer(device.to_string())),
        ),
        (
            root_name.to_string(),
            Some(Place::Volume {
                device: device.to_string(),
                root: root.to_string(),
                path: String::new(),
            }),
        ),
    ];
    let mut acc = String::new();
    for part in path.split('/').filter(|p| !p.is_empty()) {
        acc = join(&acc, part);
        crumbs.push((
            part.to_string(),
            Some(Place::Volume {
                device: device.to_string(),
                root: root.to_string(),
                path: acc.clone(),
            }),
        ));
    }
    crumbs
}

fn last(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// What a disk the space has no name for is called, by where it is, as the
/// computer itself calls it.
pub(crate) fn disk_name(root: &str) -> String {
    let steps: Vec<&str> = root.split('/').filter(|s| !s.is_empty()).collect();
    match steps[..] {
        [] => "System".into(),
        ["home" | "Users", _] => "Home".into(),
        [.., last] => last.into(),
    }
}

/// A root's icon: home, a plugged-in drive, the system disk, another disk.
pub(crate) fn root_icon(r: &Value) -> &'static str {
    if r["home"].as_bool() == Some(true) {
        "Home"
    } else if r["removable"].as_bool() == Some(true) {
        "HDD"
    } else if s(r, "mount") == "/" {
        "PC"
    } else {
        "Storage"
    }
}

/// The roots of a device: (online, roots, why).
pub(crate) fn use_roots(
    space: String,
    device: String,
) -> Resource<Option<(bool, Vec<Value>, String)>> {
    use_resource(use_reactive!(|(space, device)| async move {
        let (_, v) = get_any(format!("{}/roots", base(&space, &device))).await?;
        Some((
            v["online"].as_bool() == Some(true),
            v["roots"].as_array().cloned().unwrap_or_default(),
            s(&v, "why"),
        ))
    }))
}

/// The sidebar's volumes of one computer, under its name: each with its
/// icon and how full it is.
#[component]
pub fn DeviceVolumes(space: String, device: String, live: bool) -> Element {
    // Asked again when the device comes or goes.
    let roots = use_roots(space.clone(), device.clone());
    let mut was = use_signal(|| live);
    if *was.peek() != live {
        was.set(live);
        roots.clone().restart();
    }
    // Until it answers, the disks it had the last time (kept in the
    // browser): the rows under them stay where they are.
    let key = format!("drive.disks.{space}.{device}");
    let list = match roots() {
        Some(Some((_, list, _))) => {
            let now = serde_json::to_string(&list).unwrap_or_default();
            if storage_get(&key).as_deref() != Some(now.as_str()) {
                storage_set(&key, &now);
            }
            list
        }
        _ => storage_get(&key)
            .and_then(|kept| serde_json::from_str(&kept).ok())
            .unwrap_or_default(),
    };
    rsx! {
        document::Stylesheet { href: STYLE }
        for r in list {
            {
                let mount = s(&r, "mount");
                let p = Place::Volume { device: device.clone(), root: mount.clone(), path: String::new() };
                let (total, free) = (r["total"].as_u64().unwrap_or(0), r["free"].as_u64().unwrap_or(0));
                let title = if total > 0 { format!("{mount} · {} free of {}", human(free), human(total)) } else { mount.clone() };
                let note = (total > 0).then(|| format!("{} free", human(free)));
                rsx! {
                    crate::shell::PlaceRow {
                        key: "{mount}",
                        at: crate::nav::At { place: p, within: None },
                        label: s(&r, "name"),
                        icon: root_icon(&r),
                        note,
                        title,
                        depth: 1,
                    }
                }
            }
        }
    }
}

/// A folder on a computer's disk, live: the browser's grid or list of it,
/// a page at a time; offline, the last look the node kept.
#[component]
pub fn VolumeFolder(space: String, device: String, root: String, path: String) -> Element {
    let nav = use_nav();
    let reg = use_doc(space_doc(&space));
    let spine_doc = use_doc(spine::SPINE);
    let kinds = Kinds::load(&spine_doc.loro());
    let shell = use_shell();
    let mut hidden = use_signal(|| false);
    // Pages after the first ("Show more").
    let mut more = use_signal(Vec::<Value>::new);
    // Bumped each time the first page is asked for again (another folder,
    // hidden files shown or not): a "Show more" page asked for before it
    // is dropped, not added to the new listing (drive#64).
    let mut listing = use_signal(|| 0u64);
    let mut loading_more = use_signal(|| false);
    let roots = use_roots(space.clone(), device.clone());
    let (sp, dv, rt, pt) = (space.clone(), device.clone(), root.clone(), path.clone());
    let mut first = use_resource(use_reactive!(|(sp, dv, rt, pt)| {
        let h = hidden();
        async move {
            more.set(Vec::new());
            *listing.write() += 1;
            loading_more.set(false);
            let answer = get_any(format!(
                "{}/list?root={}&path={}&limit={PAGE}{}",
                base(&sp, &dv),
                enc(&rt),
                enc(&pt),
                if h { "&hidden=1" } else { "" }
            ))
            .await;
            // Which folder it answers (the last answer stays until the next
            // one comes: never show it under another folder's name).
            (format!("{dv}\0{rt}\0{pt}\0{h}"), answer)
        }
    }));
    let devices = space::devices(&reg.loro());
    let dname = devices
        .iter()
        .find(|d| d.id == device)
        .map_or(device.clone(), |d| d.name.clone());
    let root_name = roots()
        .flatten()
        .and_then(|(_, rs, _)| rs.into_iter().find(|r| s(r, "mount") == root))
        .map_or_else(|| root.clone(), |r| s(&r, "name"));
    let here = format!("{device}\0{root}\0{path}\0{}", hidden());
    let told = first().filter(|(at, _)| *at == here);
    let waiting = told.is_none();
    let answer = told.and_then(|(_, a)| a);
    let (code, v) = answer.unwrap_or((0, Value::Null));
    let ok = code == 200;
    let online = ok && v["online"].as_bool() == Some(true);
    let total = v["total"].as_u64().unwrap_or(0);
    let left_out = v["hidden"].as_u64().unwrap_or(0);
    let mut entries: Vec<Value> = v["entries"].as_array().cloned().unwrap_or_default();
    entries.extend(more());
    let shown = entries.len() as u64;
    let at = format!("{dname} · {root_name}");
    let items: Vec<Item> = entries
        .iter()
        .map(|e| {
            let name = s(e, "name");
            let dir = e["dir"].as_bool() == Some(true);
            Item {
                kind: kinds.of_file(&name, dir).clone(),
                size: e["size"].as_u64().unwrap_or(0),
                mtime: e["mtime"].as_i64().unwrap_or(0),
                at: format!("{at} · /{path}"),
                online,
                copies: 0,
                kept: None,
                available: None,
                src: Src::Browse {
                    device: device.clone(),
                    root: root.clone(),
                    path: join(&path, &name),
                },
                name,
                dir,
            }
        })
        .collect();

    // Its menu: hidden files, making it searchable, where it is.
    let hands = crate::item_menu::use_hands(&space);
    let full = joined(&root, &path);
    let searchable = searchable_at(&reg.loro(), &device, &full);
    let on_menu = use_callback({
        let folder = OnDisk {
            space: space.clone(),
            device: device.clone(),
            root: root.clone(),
            path: path.clone(),
            name: if path.is_empty() {
                root_name.clone()
            } else {
                last(&path).to_string()
            },
        };
        move |at: (f64, f64)| {
            // The folder can be left while its menu is up.
            let toggle = move |()| {
                if let Ok(mut on) = hidden.try_write() {
                    *on = !*on;
                }
            };
            let toggle = as_window(move || Callback::new(toggle));
            let mut rows = vec![
                MenuItem::call("Show hidden files", toggle).checked(hidden()),
                hands.copy_path(full.clone()),
            ];
            if online && !searchable {
                rows.push(MenuItem::separator());
                rows.push(search_row(shell, nav, folder.clone()));
            }
            open_menu(shell, at, rows);
        }
    });
    let next_page = {
        let (sp, dv, rt, pt) = (space.clone(), device.clone(), root.clone(), path.clone());
        move |_| {
            let (sp, dv, rt, pt) = (sp.clone(), dv.clone(), rt.clone(), pt.clone());
            async move {
                loading_more.set(true);
                let asked_in = *listing.peek();
                let offset = shown;
                let url = format!(
                    "{}/list?root={}&path={}&offset={offset}&limit={PAGE}{}",
                    base(&sp, &dv),
                    enc(&rt),
                    enc(&pt),
                    if hidden() { "&hidden=1" } else { "" }
                );
                let answer = get_any(url).await;
                if *listing.peek() != asked_in {
                    return;
                }
                if let Some((200, v)) = answer {
                    let page = v["entries"].as_array().cloned().unwrap_or_default();
                    more.write().extend(page);
                }
                loading_more.set(false);
            }
        }
    };
    let offline = !ok && s(&v, "state") == "offline";
    // Older than this space's other computers, or refused as too old to
    // browse (`outdated`, docs/protocol.md).
    let old = needs_update(&speaking(&reg), &device, Some("browse")).is_some()
        || (!ok && s(&v, "state") == "outdated");
    let held = if !ok {
        String::new()
    } else if shown < total {
        format!("{} of {} items", number(shown), number(total))
    } else {
        amount(&items)
    };
    let empty = match left_out {
        n if n > 0 && !hidden() => format!(
            "Only {} here",
            counted(usize::try_from(n).unwrap_or(0), "hidden item")
        ),
        _ => "This folder is empty".to_string(),
    };
    let failed = if offline {
        format!("{dname} is off, and this folder was not opened before")
    } else if old {
        format!("Drive on {dname} needs an update to show this")
    } else if code == 404 {
        "This folder is gone".to_string()
    } else if code == 401 {
        "Sign in to see this computer".to_string()
    } else {
        "This folder could not be read".to_string()
    };
    rsx! {
        FolderHead { amount: held, on_menu,
            span { class: "fbadges",
                if ok && !online {
                    span { class: "fbadge", title: "What it held when {dname} was last on",
                        i { class: "fdot" }
                        span { "{dname} is off now" }
                    }
                }
                if ok && old {
                    span { class: "fbadge warn",
                        span { "Drive on {dname} needs an update" }
                    }
                }
            }
            crate::keep_here::KeepHere { space: space.clone(), device: device.clone(), root: root.clone(), path: path.clone() }
        }
        if ok || waiting {
            Items { items, show_at: false, empty, loading: waiting }
        } else {
            Failed {
                words: failed,
                on_again: move |()| {
                    first.clear();
                    first.restart();
                },
            }
        }
        if ok && shown < total {
            div { class: "fnext",
                button { class: "primary ghost", disabled: loading_more(), onclick: next_page,
                    if loading_more() { "Loading…" } else { "Show {(total - shown).min(u64::from(PAGE))} more" }
                }
            }
        }
    }
}

/// A folder on a computer's disk.
#[derive(Clone, PartialEq)]
struct OnDisk {
    space: String,
    device: String,
    root: String,
    path: String,
    name: String,
}

/// Whether a folder on a computer is one search covers already: a location
/// of it, or inside one.
fn searchable_at(reg: &loro::LoroDoc, device: &str, full: &str) -> bool {
    space::locations(reg)
        .iter()
        .filter(|l| l.device == device && l.storage.is_empty())
        .any(|l| {
            let at = l.path.trim_end_matches(['/', '\\']);
            full.strip_prefix(at)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['/', '\\']))
        })
}

/// The row that makes a folder on a computer's disk searchable: a place of
/// its own in the sidebar, found by name while the computer is off.
fn search_row(shell: Shell, nav: Nav, folder: OnDisk) -> MenuItem {
    let make = move |()| make_searchable(shell, nav, folder.clone());
    let make = as_window(move || Callback::new(make));
    MenuItem::call("Make searchable", make).icon(icons::SEARCH)
}

fn make_searchable(shell: Shell, nav: Nav, folder: OnDisk) {
    // Not the page's: it goes on when the page is left.
    drive_dioxus::auth::spawn_forever(async move {
        let OnDisk {
            space,
            device,
            root,
            path,
            name,
        } = folder;
        match index_folder(&space, &device, &root, &path, &name).await {
            Ok(loc) => as_window(|| {
                let open = move |()| {
                    nav.go_home(Place::Location {
                        loc: loc.clone(),
                        path: String::new(),
                    });
                };
                shell.show_toast(
                    ToastSpec::new(format!("{name} is searchable now")).action("Open", open),
                );
            }),
            Err(why) => shell.toast(why),
        }
    });
}

/// Why a folder could not be made searchable, by the node's answer.
fn why_not(status: u16, state: &str) -> &'static str {
    match (status, state) {
        (409, _) => "This folder is searchable already",
        (_, "offline") => "That computer is off now",
        (_, "timeout") => "That computer did not answer",
        (_, "outdated") => "Drive on that computer needs an update",
        _ => "This folder could not be made searchable",
    }
}

/// Ask the node to make this folder a location: its id, or why not.
async fn index_folder(
    space: &str,
    device: &str,
    root: &str,
    path: &str,
    name: &str,
) -> Result<String, &'static str> {
    let body = serde_json::json!({ "root": root, "path": path, "name": name }).to_string();
    let (status, bytes) = crate::host::request(
        "POST",
        &format!("{}/index", base(space, device)),
        Some("application/json"),
        Some(body.into_bytes()),
    )
    .await
    .ok_or("Drive did not answer")?;
    let v: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if (200..300).contains(&status) {
        Ok(s(&v, "location"))
    } else {
        Err(why_not(status, &s(&v, "state")))
    }
}

/// The inspector's part for a picked folder on a computer's disk.
#[component]
pub fn InspectorActions(space: String, item: Item) -> Element {
    let Src::Browse { device, root, path } = item.src.clone() else {
        return rsx! {};
    };
    let shell = use_shell();
    let nav = use_nav();
    let reg = use_doc(space_doc(&space));
    let covered = searchable_at(&reg.loro(), &device, &joined(&root, &path));
    if !item.dir {
        return rsx! {};
    }
    let name = item.name;
    let findable = item.online && !covered;
    let keep = rsx! {
        crate::keep_here::KeepHere { space: space.clone(), device: device.clone(), root: root.clone(), path: path.clone() }
    };
    rsx! {
        section { class: "isec",
            if findable {
                button {
                    class: "primary ghost",
                    onclick: move |_| {
                        let (space, device, root) = (space.clone(), device.clone(), root.clone());
                        let (path, name) = (path.clone(), name.clone());
                        make_searchable(shell, nav, OnDisk { space, device, root, path, name });
                    },
                    "Make searchable"
                }
            }
            {keep}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_disk_without_a_name_is_called_as_on_its_computer() {
        assert_eq!(disk_name("/"), "System");
        assert_eq!(disk_name("/home/sam"), "Home");
        assert_eq!(disk_name("/Users/mia"), "Home");
        assert_eq!(disk_name("/run/media/sam/Tour SSD"), "Tour SSD");
        assert_eq!(disk_name("D:"), "D:");
    }

    #[test]
    fn what_did_not_work_is_said_in_plain_words() {
        assert_eq!(why_not(409, "exists"), "This folder is searchable already");
        assert_eq!(why_not(503, "offline"), "That computer is off now");
        let other = "This folder could not be made searchable";
        assert_eq!(why_not(404, "missing"), other);
        assert_eq!(why_not(500, ""), other);
    }

    #[test]
    fn a_folder_inside_a_searchable_one_is_searchable() {
        let reg = loro::LoroDoc::new();
        let l = space::Location {
            id: "l1".into(),
            name: "Songs".into(),
            device: "d1".into(),
            path: "/srv/songs".into(),
            volume: "/".into(),
            storage: String::new(),
            mirror_of: String::new(),
            index: String::new(),
            files: 0,
            bytes: 0,
            built: 0,
        };
        space::add_location(&reg, &l).unwrap();
        let at =
            |device: &str, root: &str, path: &str| searchable_at(&reg, device, &joined(root, path));
        assert!(at("d1", "/srv", "songs"));
        assert!(at("d1", "/", "srv/songs/2025"));
        assert!(!at("d1", "/", "srv/songs-old"));
        assert!(!at("d1", "/", "srv"));
        assert!(!at("d2", "/srv", "songs"));
    }
}
