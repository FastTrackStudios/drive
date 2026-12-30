//! A space's devices (online or not, their roles, pairing a new one) and
//! its storages, live.

use dioxus::prelude::*;
use drive_dioxus::{use_doc, use_drive};
use drive_files::space::SignIn;
use drive_files::{files_doc, space, space_doc};
use serde_json::Value;

use crate::browse::get_any;
use crate::browser::{human, needs_update, online, sign_in, sign_in_words, speaking};

/// Devices and storages, with the debug switch for raw documents.
#[component]
pub fn DevicesPage(space: String) -> Element {
    let mut nav = crate::browser::use_nav();
    if space.is_empty() {
        return rsx! {
            div { class: "pane",
                p { class: "empty",
                    "No space yet. On a computer: "
                    code { "drive-agent init --node <this node>/sync --space home --name \"My PC\"" }
                }
            }
        };
    }
    let ctx = use_drive();
    let out = ctx.clone();
    rsx! {
        div { class: "pane",
            if ctx.signed_in {
                h2 { class: "sec", "Account" }
                div { class: "device",
                    div { class: "dmain",
                        b { if ctx.who.is_empty() { "Signed in" } else { "{ctx.who}" } }
                        span { class: "s1", "Signed in for every app on this address · org {ctx.org}" }
                    }
                    button { class: "primary ghost", onclick: move |_| out.sign_out(), "Sign out" }
                }
            }
            h2 { class: "sec", "Devices" }
            Devices { space: space.clone() }
            h2 { class: "sec", "Storage" }
            Storage { space: space.clone() }
            h2 { class: "sec", "Developer" }
            label { class: "pin",
                input {
                    r#type: "checkbox",
                    checked: (nav.debug)(),
                    onchange: move |e: FormEvent| nav.debug.set(e.checked()),
                }
                span { "Show raw documents in the sidebar" }
            }
        }
    }
}

#[component]
fn Devices(space: String) -> Element {
    let reg = use_doc(space_doc(&space));
    let files = use_doc(files_doc(&space));
    let ctx = use_drive();
    let mut code = use_signal(|| None::<String>);
    let r = reg.loro();
    let up = online(&reg);
    let speaks = speaking(&reg);
    let devices = space::devices(&r);
    let status = (ctx.status)();
    rsx! {
        div { class: "devices",
            for d in devices.iter() {
                {
                    let live = up.contains(&d.id);
                    let signed = sign_in(&reg, status, &up, &d.id);
                    let out = matches!(signed, Some(SignIn::Ended(_)));
                    let signed = signed.map(sign_in_words);
                    let update = needs_update(&speaks, &d.id, None);
                    let held = r
                        .get_map("holdings")
                        .get(&d.id)
                        .and_then(|v| v.into_container().ok())
                        .and_then(|c| c.into_map().ok())
                        .map_or(0, |m| m.len());
                    let by = approver(&devices, &d.approved_by);
                    let build = speaks
                        .get(&d.id)
                        .and_then(|s| s.build.as_ref())
                        .map_or(String::new(), |b| format!(" · Drive {b}"));
                    let server = drive_files::placement::Role::of(&d.roles) == drive_files::placement::Role::StorageServer;
                    let active = space::active(&r, &d.id);
                    let keeps = if server {
                        "storage server · keeps everything".to_string()
                    } else if active.is_empty() {
                        "workstation · keeps its pins".to_string()
                    } else {
                        format!("workstation · working on {}", active.iter().map(|p| if p.is_empty() { "everything".to_string() } else { format!("/{p}") }).collect::<Vec<_>>().join(", "))
                    };
                    rsx! {
                        div { key: "{d.id}", class: "device",
                            span { class: if live { "dot on" } else { "dot" } }
                            div { class: "dmain",
                                b { "{d.name}" }
                                span { class: "s1", "{d.kind} · {d.os}{build}{by}" }
                                span { class: if server { "s1 role server" } else { "s1 role" }, "{keeps}" }
                                if let Some(words) = &signed {
                                    span { class: "note", "{words}" }
                                }
                                if let Some(why) = &update {
                                    span { class: "s1", "Update Drive on {d.name}: {why}." }
                                }
                            }
                            span { class: "count", "{files_said(held)} here" }
                            if let Some(why) = &update {
                                span { class: "badge warn", title: "{why}", "update Drive" }
                            }
                            span { class: if live { "badge on" } else if out { "badge warn" } else { "badge" },
                                if live { "online" } else if out { "signed out" } else { "offline" }
                            }
                            crate::working::DeviceState { files: files.clone(), reg: reg.clone(), device: d.id.clone() }
                        }
                    }
                }
            }
        }
        div { class: "capture",
            button {
                class: "primary",
                onclick: move |_| {
                    let c = reg.edit(|d| space::invite(d, "the Drive app").ok());
                    code.set(c);
                },
                "Add a device"
            }
        }
        if let Some(c) = code() {
            div { class: "pairing",
                b { "Pairing code: {c}" }
                span { "Valid ten minutes. On the new computer:" }
                code {
                    "drive-agent join --node wss://{host()}/sync --space {space} --name \"New PC\" --code {c}"
                }
            }
        }
        p { class: "hint", "A device is online while its agent is connected. {ctx.me.peek().name} (this browser) is a guest, not a device." }
    }
}

fn host() -> String {
    crate::host::host()
}

/// How the node is doing, from its answer to `GET /status`: a line, and a
/// word for its badge when it is not well.
fn node_state(answer: Option<&(u16, Value)>) -> (String, Option<&'static str>) {
    match answer {
        // (A proxy can answer for a node that is down.)
        None | Some((500.., Value::Null)) => ("not reachable from here".into(), Some("offline")),
        // An older one, or this person may not ask it.
        Some((_, v)) if v["version"].is_null() => ("always on · this server's disk".into(), None),
        Some((_, v)) => {
            let node = drive_files::node::said(v, human);
            (node.text, (!node.well).then_some("not well"))
        }
    }
}

/// ` · approved by NAME`, as it follows in a device's line. The first device
/// approved itself: it made the space.
fn approver(devices: &[space::Device], by: &str) -> String {
    match by {
        "" => String::new(),
        "created the space" => " · made this Drive".into(),
        by => {
            let name = devices.iter().find(|d| d.id == by).map(|d| &d.name);
            format!(" · approved by {}", name.map_or(by, |n| n))
        }
    }
}

fn files_said(n: usize) -> String {
    if n == 1 {
        "1 file".into()
    } else {
        format!("{n} files")
    }
}

/// The node's own row; what it says is asked again as the space changes.
#[component]
fn NodeRow(space: String, blobs: usize) -> Element {
    let rev = use_doc(space_doc(&space)).rev();
    let answer = use_resource(use_reactive!(|(space, rev)| async move {
        let _ = rev;
        get_any(format!("/status?space={}", crate::host::enc(&space))).await
    }));
    let state = answer().map(|a| node_state(a.as_ref()));
    let (line, trouble) = state.unwrap_or_else(|| ("…".into(), None));
    let well = trouble.is_none();
    let word = trouble.unwrap_or("online");
    rsx! {
        div { class: "device",
            span { class: if well { "dot on" } else { "dot" } }
            div { class: "dmain",
                b { "The server" }
            }
            span { class: "count", "{files_said(blobs)}" }
            span { class: if well { "badge on" } else { "badge warn" }, "{word}" }
            p { class: if well { "stands" } else { "stands warn" }, "{line}" }
        }
    }
}

#[component]
fn Storage(space: String) -> Element {
    let reg = use_doc(space_doc(&space));
    let r = reg.loro();
    let devices = space::devices(&r);
    let up = online(&reg);
    let count = |who: &str| -> usize {
        r.get_map("holdings")
            .get(who)
            .and_then(|v| v.into_container().ok())
            .and_then(|c| c.into_map().ok())
            .map_or(0, |m| m.len())
    };
    rsx! {
        div { class: "devices",
            NodeRow { space: space.clone(), blobs: count("node") }
            for s in space::storages(&r) {
                {
                    let by = devices.iter().find(|d| d.id == s.device).map_or("?".to_string(), |d| d.name.clone());
                    let live = up.contains(&s.device);
                    rsx! {
                        div { key: "{s.id}", class: "device",
                            span { class: if live { "dot on" } else { "dot" } }
                            div { class: "dmain",
                                b { "{s.name}" }
                                span { class: "s1", "{s.scheme} · {s.location} · run by {by}" }
                            }
                            span { class: "count", "{files_said(count(&s.id))}" }
                            span { class: if live { "badge on" } else { "badge" },
                                if live { "reachable" } else { "its device is offline" }
                            }
                        }
                    }
                }
            }
        }
        p { class: "hint",
            "Add storage from the device that will run it (its credentials stay there): "
            code { "drive-agent storage add fs|s3|webdav NAME …" }
        }
    }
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
        assert_eq!(trouble, Some("not well"));
        let well = json!({ "version": "26.12.1", "store": { "reachable": true, "bytes": 2048 } });
        let (line, trouble) = node_state(Some(&(200, well)));
        assert_eq!(line, "26.12.1 · store 2.0 KB");
        assert_eq!(trouble, None);
        // It has no `/status`, or refuses this person: no trouble of its own.
        for refused in [(404, Value::Null), (403, json!({ "error": "no" }))] {
            assert_eq!(node_state(Some(&refused)).1, None);
        }
        for gone in [None, Some(&(502, Value::Null))] {
            assert_eq!(node_state(gone).1, Some("offline"));
        }
    }
}
