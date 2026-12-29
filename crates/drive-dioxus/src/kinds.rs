//! An app's kinds in its org's spine, so Drive shows the app's documents
//! with their own icon and opens them in the app: what
//! [`crate::DriveProvider`]'s `kinds` asks for.

use dioxus::prelude::*;
use drive_client::Status;
use drive_spine::kinds::{self, Kind};

use crate::{Doc, use_doc, use_drive};

/// Registers an app's kinds, once each time the app starts; then the spine
/// is let go, so it is open no longer than an app that shows it keeps it.
#[component]
pub fn AppKinds(kinds: Vec<Kind>) -> Element {
    let mut done = use_signal(|| false);
    rsx! {
        if !done() {
            Register { kinds, on_done: move |()| done.set(true) }
        }
    }
}

/// Registers the kinds as soon as it is known what the spine holds. Before
/// that every kind looks new, and each start of the app would write all of
/// them again. With a node to ask, its copy says so; offline, this
/// device's.
#[component]
fn Register(kinds: Vec<Kind>, on_done: EventHandler<()>) -> Element {
    let ctx = use_drive();
    let spine = use_doc(drive_spine::SPINE);
    let offline = (ctx.status)() == Status::Offline;
    let known = spine.synced() || (offline && spine.restored());
    use_effect(use_reactive!(|known, kinds| {
        if known {
            register(&spine, &kinds);
            on_done.call(());
        }
    }));
    rsx! {}
}

/// Write the kinds the spine does not hold as given; no edit at all when
/// it holds every one.
fn register(spine: &Doc, kinds: &[Kind]) {
    let held = kinds::registered(&spine.peek());
    let new: Vec<&Kind> = kinds.iter().filter(|k| !held.contains(k)).collect();
    if new.is_empty() {
        return;
    }
    spine.edit(|doc| {
        for kind in new {
            if let Err(e) = kinds::register(doc, kind) {
                tracing::warn!(kind.id = %kind.id, kind.why = %e, "a kind was not registered");
            }
        }
    });
}
