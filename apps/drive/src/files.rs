//! The computers and storages of an org, in people's words: what each is,
//! whether it is on or when it was last seen, how much room it has, and its
//! folders. Adding a computer or a phone starts here.

use app_shell::ui::{IconView, icons};
use dioxus::prelude::*;
use drive_dioxus::comments::ago;
use drive_dioxus::{Doc, use_doc, use_drive};
use drive_files::space::{self, Device, Location, Volume};
use drive_files::{files_doc, space_doc, trash};
use serde_json::Value;

use crate::browse::get_any;
use crate::browser::{
    Place, device_icon, icon, needs_update, online, sign_in, sign_in_words, speaking, use_nav,
};
use crate::common::{Nothing, counted, human};
use crate::page::{Head, Meter, NotYet, quoted, use_connected};

/// Computers, storages, and the switch for developers.
#[component]
pub fn DevicesPage(space: String) -> Element {
    let mut nav = use_nav();
    if space.is_empty() {
        return rsx! {
            div { class: "pg",
                Head { title: "Devices & storage" }
                Nothing { icon: "Devices", words: "No org yet" }
            }
        };
    }
    let reg = use_doc(space_doc(&space));
    let files = use_doc(files_doc(&space));
    let connected = use_connected();
    let mut adding = use_signal(|| false);
    let ctx = use_drive();
    let out = ctx.clone();
    let r = reg.loro();
    let devices = space::devices(&r);
    let known = reg.synced() || !devices.is_empty();
    let note = if devices.is_empty() {
        String::new()
    } else {
        counted(devices.len(), "computer")
    };
    rsx! {
        div { class: "pg",
            Head { title: "Devices & storage", note,
                if known {
                    button {
                        class: if adding() { "primary ghost pgplus" } else { "primary pgplus" },
                        "aria-expanded": adding(),
                        "aria-label": if adding() { "Close" } else { "Add a computer or phone" },
                        onclick: move |_| adding.set(!adding()),
                        // A phone has the sign alone, others the words.
                        i { IconView { icon: if adding() { icons::X } else { icons::PLUS }, size: 24.0 } }
                        span { if adding() { "Close" } else { "Add a computer or phone" } }
                    }
                }
            }
            if adding() {
                AddOne { space: space.clone(), reg: reg.clone(), connected }
            }
            if !known {
                NotYet { doc: reg.clone(), rows: 3 }
            } else if devices.is_empty() {
                Nothing { icon: "Laptop", words: "No computers yet" }
            } else {
                Devices { reg: reg.clone(), files, connected }
            }
            if known {
                h2 { "Storage" }
                Storage { space, reg: reg.clone(), connected }
            }
            if ctx.signed_in {
                h2 { "Account" }
                div { class: "pgrows",
                    div { class: "pgrow",
                        div { class: "pgsays",
                            b { if ctx.who.is_empty() { "Signed in" } else { "{ctx.who}" } }
                        }
                        button { class: "primary ghost", onclick: move |_| out.sign_out(), "Sign out" }
                    }
                }
            }
            h2 { "Developer" }
            label { class: "pgswitch",
                input {
                    r#type: "checkbox",
                    checked: (nav.debug)(),
                    onchange: move |e: FormEvent| nav.debug.set(e.checked()),
                }
                "Raw documents in the sidebar"
            }
        }
    }
}

/// Every computer, with its room and its folders.
#[component]
fn Devices(reg: Doc, files: Doc, connected: bool) -> Element {
    let nav = use_nav();
    let status = (use_drive().status)();
    let r = reg.loro();
    let up = online(&reg);
    let speaks = speaking(&reg);
    let volumes = space::volumes(&r);
    let locations = space::locations(&r);
    let devices = space::devices(&r);
    rsx! {
        div { class: "pgrows",
            for d in devices.clone() {
                {
                    let live = up.contains(&d.id);
                    let update = needs_update(&speaks, &d.id, None);
                    let build = speaks.get(&d.id).and_then(|s| s.build.as_deref());
                    let signed = sign_in(&reg, status, &up, &d.id).map(sign_in_words);
                    let seen = last_seen(&d.id, &volumes, &locations);
                    let room = room(&d.id, &volumes);
                    let trash = u64::try_from(trash::to_empty(&r, &d.id)).unwrap_or(0);
                    let folders: Vec<Location> =
                        locations.iter().filter(|l| l.device == d.id && l.storage.is_empty()).cloned().collect();
                    rsx! {
                        div { key: "{d.id}", class: "pgdevice",
                            img { src: icon(device_icon(&d)), alt: "", draggable: false }
                            div { class: "pgsays",
                                b { "{d.name}" }
                                span { class: "pgunder", title: came_in(&devices, &d.approved_by, build),
                                    "{what_it_is(&d)}"
                                    if connected {
                                        " · "
                                        OnOff { on: live, seen }
                                    }
                                }
                                if let Some(words) = signed {
                                    span { class: "pgunder pgwarn", "{words}" }
                                }
                                if let Some(why) = update {
                                    span { class: "pgunder pgwarn", title: "{why}", "Its Drive needs an update" }
                                }
                                if trash > 0 {
                                    span { class: "pgunder pgwarn", "{human(trash)} in its trash" }
                                }
                                crate::working::DeviceState { files: files.clone(), reg: reg.clone(), device: d.id.clone() }
                            }
                            if let Some((free, total)) = room {
                                Room { free, total }
                            }
                            if !folders.is_empty() {
                                div { class: "pgfolders",
                                    for l in folders {
                                        button {
                                            key: "{l.id}",
                                            class: "pgchip",
                                            title: "{l.name}",
                                            onclick: {
                                                let place = Place::Location { loc: l.id.clone(), path: String::new() };
                                                move |_: MouseEvent| nav.go(place.clone())
                                            },
                                            img { src: icon("Folder"), alt: "", draggable: false }
                                            span { "{l.name}" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// `On`, or when it was last seen.
#[component]
fn OnOff(on: bool, seen: Option<i64>) -> Element {
    rsx! {
        span { class: if on { "pgon on" } else { "pgon" },
            i {}
            "{on_or_seen(on, seen)}"
        }
    }
}

/// What is free of a computer's disks.
#[component]
fn Room(free: u64, total: u64) -> Element {
    let used = crate::page::percent(total - free, total);
    let words = format!("{} free of {}", human(free), human(total));
    let tone = if used >= 90 { "warn" } else { "" };
    rsx! {
        div { class: "pgroom",
            span { "{words}" }
            Meter { percent: used, label: "{words}", tone }
        }
    }
}

/// What to do on the one that is added: a computer runs a command that
/// holds a code made for it, a phone opens this address.
#[component]
fn AddOne(space: String, reg: Doc, connected: bool) -> Element {
    let shell = app_shell::ui::use_shell();
    let mut name = use_signal(String::new);
    let mut code = use_signal(|| None::<String>);
    let origin = crate::host::origin();
    // The address a phone opens; this computer's own name for itself leads
    // nowhere from there.
    let link = (!is_this_computer(&crate::host::host())).then(|| origin.clone());
    let copy = move |text: &str, done: &str| {
        if crate::host::copy_text(text) {
            shell.toast(done);
        } else {
            shell.toast("Could not copy");
        }
    };
    let for_computer = move |_| {
        // One code is good for one computer: a second press makes another.
        let Some(c) = reg.edit(|d| space::invite(d, "the Drive app").ok()) else {
            shell.toast("Could not make a code");
            return;
        };
        copy(
            &setup_command(&origin, &space, &name(), &c),
            "Copied: run it on the new computer within 10 minutes",
        );
        code.set(Some(c));
    };
    rsx! {
        div { class: "pgadd",
            div { class: "pgway",
                b { "Computer" }
                input {
                    "aria-label": "Name of the computer",
                    placeholder: "Name",
                    value: "{name}",
                    oninput: move |e| name.set(e.value()),
                }
                button { class: "primary", disabled: !connected, onclick: for_computer, "Copy setup command" }
                if let Some(c) = code() {
                    span { class: "pgcode", "{c}" }
                    span { class: "pgunder", "Good for 10 minutes" }
                }
            }
            if let Some(link) = link {
                div { class: "pgway",
                    b { "Phone or tablet" }
                    span { class: "pglink", "{link}" }
                    button {
                        class: "primary ghost",
                        onclick: move |_| copy(&link, "Link copied"),
                        "Copy link"
                    }
                }
            }
        }
    }
}

/// This server's own row, and what is wrong with it, if anything; asked again
/// as the org changes.
#[component]
fn NodeRow(space: String, reg: Doc, kept: String, connected: bool) -> Element {
    let rev = reg.rev();
    let answer = use_resource(use_reactive!(|(space, rev)| async move {
        let _ = rev;
        get_any(format!("/status?space={}", crate::host::enc(&space))).await
    }));
    let state = answer().map(|a| node_state(a.as_ref()));
    let (line, trouble) = state.unwrap_or_default();
    rsx! {
        div { class: "pgrow",
            img { src: icon("Server"), alt: "", draggable: false }
            div { class: "pgsays",
                b { "This server" }
                span { class: "pgunder", title: "{line}",
                    "{kept}"
                    if connected {
                        " · "
                        OnOff { on: !trouble, seen: None::<i64> }
                    }
                }
                if trouble {
                    span { class: "pgunder pgwarn", "{line}" }
                }
            }
        }
    }
}

/// This server and every storage a computer runs, with how much each keeps.
#[component]
fn Storage(space: String, reg: Doc, connected: bool) -> Element {
    let r = reg.loro();
    let devices = space::devices(&r);
    let up = online(&reg);
    let kept = |who: &str| counted(held(&r, who), "file");
    rsx! {
        div { class: "pgrows",
            NodeRow { space, reg: reg.clone(), kept: kept("node"), connected }
            for s in space::storages(&r) {
                {
                    let on = devices.iter().find(|d| d.id == s.device).map(|d| d.name.clone());
                    let live = up.contains(&s.device);
                    let (picture, what) = storage_kind(&s.scheme);
                    let what = match on {
                        Some(on) => format!("{what} on {on}"),
                        None => what.to_string(),
                    };
                    rsx! {
                        div { key: "{s.id}", class: "pgrow",
                            img { src: icon(picture), alt: "", draggable: false }
                            div { class: "pgsays",
                                b { "{s.name}" }
                                span { class: "pgunder", title: "{s.location}",
                                    "{what} · {kept(&s.id)}"
                                    if connected {
                                        " · "
                                        OnOff { on: live, seen: None::<i64> }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

// ── in words ────────────────────────────────────────────────────────────

/// `Laptop · macOS`: what a computer is, as its picture shows it.
pub fn what_it_is(d: &Device) -> String {
    let what = match device_icon(d) {
        "PC" => "Computer",
        "Mobile" => "Phone",
        other => other,
    };
    let os = match d.os.to_lowercase().as_str() {
        "linux" => "Linux",
        "macos" | "darwin" => "macOS",
        "windows" => "Windows",
        "ios" => "iOS",
        "android" => "Android",
        _ => return what.to_string(),
    };
    format!("{what} · {os}")
}

/// How this server is doing, from its answer to `GET /status`, and whether
/// that is trouble.
fn node_state(answer: Option<&(u16, Value)>) -> (String, bool) {
    match answer {
        // (A proxy can answer for a server that is down.)
        None | Some((500.., Value::Null)) => ("It can't be reached from here".into(), true),
        // An older one, or this person may not ask it.
        Some((_, v)) if v["version"].is_null() => (String::new(), false),
        Some((_, v)) => {
            let node = drive_files::node::said(v, human);
            (node.text, !node.well)
        }
    }
}

/// `Drive 26.12.1 · approved by Studio PC`: the Drive a computer runs, and
/// who let it in. The first computer approved itself: it made the org.
fn came_in(devices: &[Device], by: &str, build: Option<&str>) -> String {
    let by = match by {
        "" => None,
        "created the space" => Some("made this Drive".to_string()),
        by => {
            let name = devices.iter().find(|d| d.id == by).map(|d| &d.name);
            Some(format!("approved by {}", name.map_or(by, |n| n)))
        }
    };
    let build = build.map(|b| format!("Drive {b}"));
    build.into_iter().chain(by).collect::<Vec<_>>().join(" · ")
}

pub fn on_or_seen(on: bool, seen: Option<i64>) -> String {
    match seen {
        _ if on => "On".to_string(),
        Some(at) => format!("Last seen {}", ago(at)),
        None => "Off".to_string(),
    }
}

/// When a computer last said anything: it reports its disks every ten
/// minutes, and a folder whenever it has looked through it.
pub fn last_seen(device: &str, volumes: &[Volume], locations: &[Location]) -> Option<i64> {
    let disks = volumes
        .iter()
        .filter(|v| v.device == device)
        .map(|v| v.seen);
    let folders = locations
        .iter()
        .filter(|l| l.device == device)
        .map(|l| l.built);
    disks.chain(folders).max().filter(|at| *at > 0)
}

/// What is free and what there is on the disks a computer had when it last
/// reported them (one unplugged since is still listed, by its old report).
fn room(device: &str, volumes: &[Volume]) -> Option<(u64, u64)> {
    const ONE_REPORT_MS: i64 = 60_000;
    let own = || {
        volumes
            .iter()
            .filter(move |v| v.device == device && v.total > 0)
    };
    let last = own().map(|v| v.seen).max()?;
    let (free, total) =
        own()
            .filter(|v| v.seen >= last - ONE_REPORT_MS)
            .fold((0u64, 0u64), |(free, total), v| {
                let (has, all) = (v.free.max(0) as u64, v.total as u64);
                (free + has.min(all), total + all)
            });
    Some((free, total))
}

/// A storage's picture and what it is.
fn storage_kind(scheme: &str) -> (&'static str, &'static str) {
    match scheme {
        "s3" => ("Drive-AmazonS3", "Cloud storage"),
        "webdav" => ("Drive-DAV", "Network storage"),
        _ => ("HDD", "Disk"),
    }
}

/// How many files a computer or a storage keeps for the Drive.
fn held(r: &loro::LoroDoc, who: &str) -> usize {
    r.get_map("holdings")
        .get(who)
        .and_then(|v| v.into_container().ok())
        .and_then(|c| c.into_map().ok())
        .map_or(0, |m| m.len())
}

/// Whether a host is only this computer's own name for itself.
fn is_this_computer(host: &str) -> bool {
    ["localhost", "127.", "[::1]"]
        .iter()
        .any(|own| host.starts_with(own))
}

/// What a new computer runs to join: `origin` is this server's address.
fn setup_command(origin: &str, space: &str, name: &str, code: &str) -> String {
    let node = match origin.split_once("://") {
        Some(("http", host)) => format!("ws://{host}/sync"),
        Some((_, host)) => format!("wss://{host}/sync"),
        None => format!("wss://{origin}/sync"),
    };
    let name = match name.trim() {
        "" => "New computer",
        n => n,
    };
    format!(
        "drive join --node {} --space {} --name {} --code {}",
        quoted(&node),
        quoted(space),
        quoted(name),
        quoted(code),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_node_says_how_it_is_when_it_can_be_asked() {
        let sick = json!({ "version": "26.12.1", "store": { "reachable": false } });
        let (line, trouble) = node_state(Some(&(503, sick)));
        assert_eq!(line, "26.12.1 · its store does not open");
        assert!(trouble);
        let well = json!({ "version": "26.12.1", "store": { "reachable": true, "bytes": 2048 } });
        let (line, trouble) = node_state(Some(&(200, well)));
        assert_eq!(line, "26.12.1 · store 2.0 KB");
        assert!(!trouble);
        // It has no `/status`, or refuses this person: no trouble of its own.
        for refused in [(404, Value::Null), (403, json!({ "error": "no" }))] {
            assert!(!node_state(Some(&refused)).1);
        }
        for gone in [None, Some(&(502, Value::Null))] {
            assert!(node_state(gone).1);
        }
    }

    #[test]
    fn a_computer_says_what_it_runs_and_who_let_it_in() {
        let studio = device("Studio PC", "computer", "linux");
        let said = |by: &str, build| came_in(std::slice::from_ref(&studio), by, build);
        assert_eq!(
            said("d", Some("26.12.1")),
            "Drive 26.12.1 · approved by Studio PC"
        );
        assert_eq!(said("gone", None), "approved by gone");
        assert_eq!(said("created the space", None), "made this Drive");
        assert_eq!(said("", None), "");
    }

    fn device(name: &str, kind: &str, os: &str) -> Device {
        Device {
            id: "d".into(),
            name: name.into(),
            kind: kind.into(),
            os: os.into(),
            roles: Vec::new(),
            approved_by: String::new(),
            added: 0,
        }
    }

    fn disk(device: &str, total: i64, free: i64, seen: i64) -> Volume {
        Volume {
            device: device.into(),
            name: String::new(),
            mount: "/".into(),
            fs: String::new(),
            total,
            free,
            removable: false,
            seen,
        }
    }

    #[test]
    fn a_computer_is_what_it_looks_like() {
        for (name, kind, os, what) in [
            ("Studio PC", "computer", "linux", "Computer · Linux"),
            ("Mia's Laptop", "computer", "linux", "Laptop · Linux"),
            ("MacBook Air", "computer", "macos", "Laptop · macOS"),
            ("Mia's iPhone", "computer", "ios", "Phone · iOS"),
            ("Kitchen", "tablet", "ios", "Tablet · iOS"),
            ("Kitchen", "laptop", "", "Laptop"),
            ("Pocket", "computer", "android", "Phone · Android"),
            // It has microphones; it is no phone.
            ("Microphone PC", "computer", "windows", "Computer · Windows"),
        ] {
            assert_eq!(what_it_is(&device(name, kind, os)), what);
        }
        let server = Device {
            roles: vec![drive_files::placement::STORAGE_SERVER.into()],
            ..device("Laptop in the closet", "computer", "linux")
        };
        assert_eq!(what_it_is(&server), "Server · Linux");
    }

    #[test]
    fn a_computers_room_is_that_of_the_disks_it_has_now() {
        let disks = [
            disk("pc", 1000, 400, 900_000),
            disk("pc", 500, 100, 900_010),
            // Unplugged an hour ago.
            disk("pc", 8000, 8000, 10),
            disk("other", 70, 7, 900_000),
        ];
        assert_eq!(room("pc", &disks), Some((500, 1500)));
        assert_eq!(room("phone", &disks), None);
        assert_eq!(last_seen("pc", &disks, &[]), Some(900_010));
        assert_eq!(last_seen("phone", &disks, &[]), None);
    }

    #[test]
    fn on_is_said_before_when_it_was_seen() {
        assert_eq!(on_or_seen(true, Some(5)), "On");
        assert_eq!(on_or_seen(false, None), "Off");
        assert!(on_or_seen(false, Some(5)).starts_with("Last seen "));
    }

    #[test]
    fn the_setup_command_goes_where_this_app_is_from() {
        assert_eq!(
            setup_command("https://drive.example", "home", " Mia's PC ", "K7Q2XM"),
            r"drive join --node wss://drive.example/sync --space home --name 'Mia'\''s PC' --code K7Q2XM"
        );
        assert_eq!(
            setup_command("http://10.0.0.2:8096", "home", "", "K7Q2XM"),
            "drive join --node ws://10.0.0.2:8096/sync --space home --name 'New computer' --code K7Q2XM"
        );
        assert!(is_this_computer("127.0.0.1:8096"));
        assert!(is_this_computer("localhost:8096"));
        assert!(!is_this_computer("drive.example"));
    }
}
