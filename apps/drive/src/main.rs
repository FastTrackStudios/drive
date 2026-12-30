//! The Drive app: the file browser for everything a space keeps (its own
//! synced tree, every computer's locations, storages, the apps' documents),
//! with its protection, its devices, and the spine (the one inbox, the one
//! calendar, notes).

mod browse;
mod browser;
mod calendar;
mod carry;
mod catalog;
mod columns;
mod common;
mod computer;
mod day;
mod documents;
mod files;
mod folder;
mod folder_keep;
mod history;
mod host;
mod inbox;
mod item_menu;
mod items;
mod keep_here;
mod links;
// In a phone's web view a file opens in the system's Quick Look.
#[cfg_attr(feature = "mobile", allow(dead_code, unused_imports))]
mod look;
mod mobile;
mod move_to;
mod nav;
mod newest;
mod notes;
mod open;
mod orgs;
mod page;
mod phone;
#[cfg(any(
    feature = "mobile",
    feature = "native",
    all(test, not(target_arch = "wasm32"))
))]
#[cfg_attr(not(any(feature = "mobile", feature = "native")), allow(dead_code))]
mod pictures;
mod project_list;
mod projects;
mod results;
mod review;
mod rule_words;
mod rules;
mod saves;
mod select;
mod send;
mod settle;
mod share_keep;
mod shell;
mod sites;
mod tags;
mod together;
mod uploads;
mod working;

#[cfg(feature = "desktop")]
mod desktop;
use dioxus::prelude::*;
use drive_dioxus::DriveProvider;

use calendar::Calendar;
use documents::Everything;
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
    let restarts = use_restarts();
    rsx! {
        document::Title { "Drive" }
        document::Meta { name: "viewport", content: "width=device-width, initial-scale=1, viewport-fit=cover" }
        document::Stylesheet { href: STYLE }
        document::Stylesheet { href: common::STYLE }
        document::Stylesheet { href: tags::STYLE }
        document::Stylesheet { href: rules::STYLE }
        document::Stylesheet { href: project_list::STYLE }
        document::Stylesheet { href: mobile::STYLE }
        document::Stylesheet { href: folder::STYLE }
        // The icons nearly every page draws, there before their rows are.
        for name in ["Folder", "Document", "Image", "Audio", "Video"] {
            document::Link { key: "{name}", rel: "preload", r#as: "image", href: browser::icon(name) }
        }
        document::Stylesheet { href: page::STYLE }
        document::Stylesheet { href: day::STYLE }
        document::Stylesheet { href: select::STYLE }
        document::Stylesheet { href: history::STYLE }
        document::Stylesheet { href: phone::STYLE }
        document::Stylesheet { href: links::STYLE }
        // Keys only take in a list, hence the list of one.
        for restart in [restarts] {
            DriveProvider { key: "{restart}", shell::Browser {} }
        }
    }
}

/// How many times the app has started over in place. Signing out or moving
/// to another org starts a desktop's program again; a phone cannot run a
/// second copy of it, so there the app draws everything again, from its
/// provider down, under a new key.
#[cfg(feature = "mobile")]
fn use_restarts() -> u32 {
    let count = use_signal_sync(|| 0u32);
    use_hook(move || {
        drive_dioxus::env::set_restart(move || {
            // A copy of the signal: a signal is one handle to its value.
            let mut count = count;
            *count.write() += 1;
        });
    });
    count()
}

#[cfg(not(feature = "mobile"))]
fn use_restarts() -> u32 {
    0
}
