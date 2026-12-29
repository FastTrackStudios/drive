//! The frame both dialogs share: a panel in the middle of a wide screen, a
//! sheet from the bottom of a phone. It has the title, the way to the
//! folder, the search and the keys; the list and the footer are the
//! dialog's own.

use dioxus::prelude::*;

use super::look::{Handle, Look, Step, focus};
use super::model;
use crate::{Status, use_drive};

const CSS: &str = include_str!("files.css");

/// Lucide's outlines (ISC), in a box of 24.
const SEARCH: &[&str] = &["M19 11a8 8 0 1 1-16 0 8 8 0 0 1 16 0z", "m21 21-4.3-4.3"];
const CLOSE: &[&str] = &["M18 6 6 18", "m6 6 12 12"];
const BACK: &[&str] = &["m15 18-6-6 6-6"];
const NEW_FOLDER: &[&str] = &[
    "M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z",
    "M12 10v6",
    "M9 13h6",
];

/// Remember what had the keyboard, before the dialog takes it.
const ARRIVE: &str = "window.dfdBack=document.activeElement;";

/// While the dialog is open: keep `--dfd-kb` at the height of a phone's
/// keyboard, which covers a fixed element rather than moving it. Once it is
/// gone: give the keyboard back, unless something else took it.
const STAY: &str = "
const root=document.getElementById('dfd'),back=window.dfdBack,view=window.visualViewport;
if(root){
  const fit=()=>{
    const under=root.getBoundingClientRect().bottom-(view.offsetTop+view.height);
    root.style.setProperty('--dfd-kb',Math.max(0,Math.round(under))+'px');
  };
  if(view){view.addEventListener('resize',fit);view.addEventListener('scroll',fit);fit();}
  const gone=new MutationObserver(()=>{
    if(root.isConnected)return;
    gone.disconnect();
    if(view){view.removeEventListener('resize',fit);view.removeEventListener('scroll',fit);}
    const on=document.activeElement;
    if((!on||on===document.body)&&back&&back.isConnected&&back.focus)back.focus({preventScroll:true});
  });
  gone.observe(document.body,{childList:true,subtree:true});
}
";

/// Whether fingers are how this screen is used: there, no keyboard comes up
/// unasked.
pub fn by_touch() -> bool {
    match crate::env::eval_f64("matchMedia('(pointer: coarse)').matches ? 1 : 0") {
        Some(coarse) => coarse > 0.0,
        None => cfg!(any(target_os = "ios", target_os = "android")),
    }
}

/// An outline in the colour of the text around it.
fn outline(paths: &'static [&'static str], size: u32) -> Element {
    rsx! {
        svg {
            width: "{size}",
            height: "{size}",
            view_box: "0 0 24 24",
            fill: "none",
            stroke: "currentColor",
            stroke_width: "2",
            stroke_linecap: "round",
            stroke_linejoin: "round",
            style: "width:{size}px;height:{size}px;flex:none;display:block;",
            for d in paths.iter() {
                path { d: "{d}" }
            }
        }
    }
}

/// Says that the dialogs' styles are on the page, for the ones after.
#[derive(Clone)]
struct Styled;

/// The dialogs' styles, put on the page once.
#[component]
fn Styles() -> Element {
    let first = use_hook(|| {
        let first = try_consume_context::<Styled>().is_none();
        if first {
            dioxus::dioxus_core::provide_root_context(Styled);
        }
        first
    });
    rsx! {
        if first {
            document::Style { {CSS} }
        }
    }
}

/// Move through the rows on the keys that do so anywhere in the dialog.
/// `false`: it is another key.
fn moves(look: Look, key: &str, extend: bool) -> bool {
    let step = match key {
        "ArrowDown" => Step::By(1),
        "ArrowUp" => Step::By(-1),
        "PageDown" => Step::By(10),
        "PageUp" => Step::By(-10),
        _ => return false,
    };
    look.step(step, extend);
    true
}

/// The character a key types, when it types one that starts a search.
fn typed(e: &KeyboardEvent) -> Option<String> {
    let keys = e.modifiers();
    if keys.ctrl() || keys.meta() || keys.alt() {
        return None;
    }
    match e.key() {
        Key::Character(c) if !c.trim().is_empty() => Some(c),
        _ => None,
    }
}

/// A key pressed anywhere but in a field.
fn on_key(look: Look, e: &KeyboardEvent, on_close: EventHandler<()>) {
    let key = e.key().to_string();
    let extend = e.modifiers().shift();
    match key.as_str() {
        "Escape" => on_close.call(()),
        "Backspace" => look.up(),
        "Home" => look.step(Step::First, extend),
        "End" => look.step(Step::Last, extend),
        key if moves(look, key, extend) => {}
        _ => match typed(e) {
            Some(c) => {
                let mut query = look.query.peek().clone();
                query.push_str(&c);
                look.search(&query);
                focus(look.field);
            }
            None => return,
        },
    }
    e.prevent_default();
}

/// A key pressed in the search field. Escape empties it first, and closes
/// the dialog only when there is nothing in it.
fn on_search_key(look: Look, e: &KeyboardEvent, on_enter: EventHandler<()>) {
    let key = e.key().to_string();
    let empty = look.query.peek().is_empty();
    if key == "Escape" && empty {
        return;
    }
    e.stop_propagation();
    if e.is_composing() {
        return;
    }
    match key.as_str() {
        "Escape" => look.search(""),
        "Enter" if look.chosen.peek().is_empty() => {
            look.step(Step::First, false);
            focus(look.list);
        }
        "Enter" => on_enter.call(()),
        key if moves(look, key, false) => {}
        _ => return,
    }
    e.prevent_default();
}

/// The frame. `last` is the last thing Tab reaches; `taps_open`: a tap on
/// a file is the whole answer, so a phone needs no footer; `on_new`: a new
/// folder can be made here.
#[component]
pub fn Sheet(
    look: Look,
    title: String,
    last: Handle,
    #[props(default)] taps_open: bool,
    #[props(default)] on_new: Option<EventHandler<()>>,
    on_enter: EventHandler<()>,
    on_close: EventHandler<()>,
    children: Element,
) -> Element {
    let status = use_drive().status;
    let mut panel: Handle = use_signal(|| None);
    use_hook(|| {
        let _ = document::eval(ARRIVE);
    });

    let trail = look.trail();
    let deep = !trail.is_empty();
    let folder = trail.last().map(|(_, name)| name.clone());
    let steps = model::steps(trail);
    let end = steps.len() - 1;
    let query = (look.query)();

    // Pulling the sheet down by its bar puts it away.
    let mut held = use_signal(|| None::<f64>);
    let mut pulled = use_signal(|| 0.0_f64);
    let pull = pulled();
    let moved = (pull > 0.0).then(|| format!("transform:translateY({pull:.0}px);transition:none;"));

    rsx! {
        Styles {}
        div {
            id: "dfd",
            class: if taps_open { "dfd taps" } else { "dfd" },
            onmounted: move |_| {
                let _ = document::eval(STAY);
            },
            // What happens in the dialog is not the app's to act on.
            onkeydown: move |e: KeyboardEvent| {
                e.stop_propagation();
                on_key(look, &e, on_close);
            },
            onclick: move |e: MouseEvent| e.stop_propagation(),
            ondoubleclick: move |e: MouseEvent| e.stop_propagation(),
            onpointerdown: move |e: PointerEvent| e.stop_propagation(),
            div {
                class: "dfd-scrim",
                onclick: move |_| {
                    if !look.just_moved() {
                        on_close.call(());
                    }
                },
            }
            // Tab goes round: from before the first to the last, and back.
            div { tabindex: "0", "aria-hidden": "true", onfocus: move |_| focus(last) }
            div {
                class: if deep { "dfd-panel deep" } else { "dfd-panel" },
                role: "dialog",
                "aria-modal": "true",
                "aria-label": "{title}",
                tabindex: "-1",
                style: moved,
                onmounted: move |e: MountedEvent| panel.set(Some(e.data())),
                div {
                    class: "dfd-grab",
                    onpointerdown: move |e: PointerEvent| {
                        held.set(Some(e.client_coordinates().y));
                    },
                    onpointermove: move |e: PointerEvent| {
                        if let Some(from) = held() {
                            pulled.set((e.client_coordinates().y - from).max(0.0));
                        }
                    },
                    onpointerup: move |_| {
                        held.set(None);
                        if pulled() > 100.0 {
                            on_close.call(());
                        } else {
                            pulled.set(0.0);
                        }
                    },
                    onpointercancel: move |_| {
                        held.set(None);
                        pulled.set(0.0);
                    },
                    div {}
                }
                div { class: "dfd-head",
                    if deep {
                        button {
                            class: "dfd-back",
                            "aria-label": "Back",
                            onclick: move |_| look.up(),
                            {outline(BACK, 24)}
                        }
                    }
                    div { class: "dfd-title", "{title}" }
                    if let Some(folder) = folder {
                        div { class: "dfd-here", "{folder}" }
                    }
                    if status() == Status::Offline {
                        span { class: "dfd-pill", "Offline" }
                    }
                    button {
                        class: "dfd-shut",
                        "aria-label": "Close",
                        onclick: move |_| on_close.call(()),
                        {outline(CLOSE, 20)}
                    }
                }
                div { class: "dfd-tools",
                    div { class: "dfd-way",
                        for (i , (to , name)) in steps.into_iter().enumerate() {
                            div { key: "{i}", class: "dfd-step",
                                if i > 0 {
                                    span { class: "dfd-sep", "aria-hidden": "true", "›" }
                                }
                                if i == end {
                                    span { class: "dfd-crumb now", title: "{name}", "{name}" }
                                } else {
                                    button {
                                        class: "dfd-crumb",
                                        title: "{name}",
                                        onclick: move |_| look.go(to),
                                        "{name}"
                                    }
                                }
                            }
                        }
                    }
                    if let Some(on_new) = on_new {
                        button {
                            class: "dfd-new",
                            "aria-label": "New folder",
                            onclick: move |_| on_new.call(()),
                            {outline(NEW_FOLDER, 18)}
                            span { "New folder" }
                        }
                    }
                    div { class: "dfd-search",
                        {outline(SEARCH, 14)}
                        input {
                            r#type: "text",
                            placeholder: "Search",
                            "aria-label": "Search",
                            "enterkeyhint": "search",
                            autocomplete: "off",
                            spellcheck: "false",
                            value: "{query}",
                            onmounted: move |e: MountedEvent| {
                                let mut field = look.field;
                                field.set(Some(e.data()));
                            },
                            oninput: move |e: FormEvent| look.search(&e.value()),
                            onkeydown: move |e: KeyboardEvent| on_search_key(look, &e, on_enter),
                        }
                        if !query.is_empty() {
                            button {
                                class: "dfd-clear",
                                "aria-label": "Clear",
                                onclick: move |_| {
                                    look.search("");
                                    focus(look.field);
                                },
                                {outline(CLOSE, 14)}
                            }
                        }
                    }
                }
                {children}
            }
            div { tabindex: "0", "aria-hidden": "true", onfocus: move |_| focus(panel) }
        }
    }
}

/// The button that does what the dialog is for. It keeps its place in the
/// Tab order while there is nothing to do, so Tab still goes round.
#[component]
pub fn Act(label: String, ready: bool, last: Handle, on_act: EventHandler<()>) -> Element {
    rsx! {
        button {
            class: if ready { "dfd-act" } else { "dfd-act off" },
            "aria-disabled": "{!ready}",
            onmounted: move |e: MountedEvent| {
                let mut last = last;
                last.set(Some(e.data()));
            },
            onclick: move |_| {
                if ready {
                    on_act.call(());
                }
            },
            "{label}"
        }
    }
}
