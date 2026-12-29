//! The Drive app: the file browser for everything a space keeps (its own
//! synced tree, every computer's locations, storages, the apps' documents),
//! with its protection, its devices, and the spine (the one inbox, the one
//! calendar, notes).

mod browse;
mod browser;
mod calendar;
mod catalog;
mod common;
mod day;
mod files;
mod host;
mod inbox;
mod items;
mod mobile;
mod nav;
mod notes;
mod orgs;
mod projects;
mod rules;
mod shell;
mod sites;
mod tags;

#[cfg(feature = "desktop")]
mod desktop;
use dioxus::prelude::*;
use drive_dioxus::{DriveProvider, use_docs};

use calendar::Calendar;
use inbox::Inbox;

const STYLE: Asset = asset!("/assets/drive.css");

fn main() {
    // Warnings and up: Loro reports its encoding at INFO, which floods the console.
    // Natively: logs to stderr and traces to an OTLP collector when one is
    // named (OTEL_EXPORTER_OTLP_TRACES_ENDPOINT); in a browser, the console.
    #[cfg(feature = "native")]
    let _telemetry =
        app_shell_native::telemetry::init("drive-app", "warn,drive=info,drive_dioxus=info");
    #[cfg(not(feature = "native"))]
    dioxus::logger::init(dioxus::logger::tracing::Level::WARN).expect("the logger starts once");
    // Drawn by Blitz on a desktop or a phone: the window has no system
    // frame, the shell's title bar is its frame (app-shell-native). Its
    // timers and HTTP are Tokio's and Blitz's event loop runs none, so a
    // runtime is started here and kept for the app's life.
    #[cfg(feature = "native")]
    {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a Tokio runtime");
        let _entered = runtime.enter();
        // The desktop app: in the menu bar, its window on demand.
        #[cfg(feature = "desktop")]
        {
            desktop::run();
            return;
        }
        #[cfg(not(feature = "desktop"))]
        app_shell_native::launch(
            App,
            no_popout,
            app_shell_native::Config {
                title: "Drive".to_owned(),
                size: (1440.0, 900.0),
                system_decorations: false,
                // `shot <path.png>` on the app's control socket
                // ($XDG_RUNTIME_DIR/app-shell/drive.sock).
                control: Some("drive".to_owned()),
                // The window's app id on Linux (the desktop app's, src/desktop.rs).
                app_id: Some("app.fasttrackstudio.drive".to_owned()),
            },
        );
    }
    #[cfg(not(feature = "native"))]
    dioxus::launch(App);
}

/// Drive opens no pop-out windows yet.
#[cfg(feature = "native")]
fn no_popout(_: app_shell::WindowId) -> Element {
    rsx! {}
}

#[component]
fn App() -> Element {
    rsx! {
        document::Title { "Drive" }
        document::Meta { name: "viewport", content: "width=device-width, initial-scale=1, viewport-fit=cover" }
        document::Stylesheet { href: STYLE }
        document::Stylesheet { href: common::STYLE }
        document::Stylesheet { href: tags::STYLE }
        document::Stylesheet { href: rules::STYLE }
        document::Stylesheet { href: mobile::STYLE }
        document::Stylesheet { href: day::STYLE }
        DriveProvider { shell::Browser {} }
    }
}

use browser::app_label;

fn document_apps<'a>(ids: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut apps: Vec<_> = ids
        .into_iter()
        .map(|id| id.split(':').next().unwrap_or(""))
        .collect();
    apps.sort_unstable();
    apps.dedup();
    apps
}

#[cfg(test)]
#[test]
fn document_app_groups_are_unique_for_interleaved_documents() {
    assert_eq!(
        document_apps(["studio:set:one", "meals:recipe:two", "studio:set:three"]),
        ["meals", "studio"]
    );
}

/// Everything the node keeps, by app, with who is in it right now.
#[component]
fn Everything() -> Element {
    let docs = use_docs("");
    let list = docs();
    let apps = document_apps(list.iter().map(|doc| doc.id.as_str()));
    rsx! {
        section { class: "pane",
            div { class: "panehead",
                h1 { "Raw documents" }
                span { class: "count", "{list.len()} documents" }
            }
            p { class: "hint", "Every document on this node, from every app. Live: the dot shows who has it open." }
            for app in apps {
                div { key: "{app}", class: "group",
                    h2 { "{app_label(app)}" }
                    div { class: "cards",
                        for d in list.iter().filter(|d| d.id.split(':').next() == Some(app)) {
                            a { key: "{d.id}", class: "card", href: "{link_for(&d.id)}",
                                b { "{name_for(&d.id)}" }
                                span { class: "meta",
                                    if d.peers > 0 {
                                        span { class: "live" }
                                        "{d.peers} here · "
                                    }
                                    "{kb(d.bytes)}"
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn link_for(id: &str) -> String {
    let mut parts = id.splitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("studio"), Some("set"), Some(set)) => format!("/studio/set/{set}"),
        (Some("meals"), _, _) => "/meals/".into(),
        (Some("frame"), Some(rest), more) => format!(
            "/frame/?doc={}",
            more.map_or(rest.to_string(), |m| format!("{rest}:{m}"))
        ),
        _ => "/".into(),
    }
}

fn name_for(id: &str) -> String {
    id.split_once(':')
        .map_or(id.to_string(), |(_, rest)| rest.replace(':', " · "))
}

fn kb(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    }
}
