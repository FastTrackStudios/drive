//! The window, on app-shell: a Spacedrive-style sidebar of places, a
//! unified top bar (back and forward, where the tab is, search, the view
//! and the inspector), and one place in the content area. A second tab
//! (Open in new tab, or ⌘/Ctrl-click or middle-click a place) brings the
//! tab bar; each tab has its own place, selection, view and history.
//!
//! The layout and the sidebar are kept in the browser, per org.

use app_shell::ui::{
    AppShell, BarButton, FormFactor, Icon, IconView, MenuItem, SearchField, Shell, Sidebar,
    SidebarMode, SidebarSection, SidebarState, SidebarSwitcher, TabCtx, TabKind, TabKinds, Tabs,
    ToolbarButton, ToolbarGroup, TopBar, icons, use_shell, use_sidebar_mode,
};
use app_shell::{PaneId, Side, Target, Theme, Workspace};
use dioxus::prelude::*;
use drive_dioxus::ui::Avatars;
use drive_dioxus::{Status, use_doc, use_docs, use_drive};
use drive_files::space::SignIn;
use drive_files::{files_doc, space, space_doc, tree};
use drive_spine as spine;
use drive_spine::kinds::Kinds;

use crate::browser::{
    Content, Inspector, NotSaved, Preview, any_not_saved, app_label, device_icon, get, online,
    plural, project_icon, s, sign_in, sign_in_words, use_edits_provider, use_quick_look,
};
use crate::carry::Carry;
use crate::mobile::{self, MobileHost, Naming};
use crate::nav::{
    At, InTab, Nav, Navs, Place, Sort, Store, TAB_KIND, View, new_pane, storage_get, storage_set,
    use_nav,
};
use crate::phone;

/// Drive's colours on the shell's variables: the Studio prototype's dark
/// palette, laid out like Spacedrive (a sidebar a shade apart, a quiet top
/// bar, the teal accent).
fn theme() -> Theme {
    Theme::dark()
        .set("--as-bg", "#0b0b0e")
        .set("--as-surface", "#141417")
        .set("--as-raised", "#1f1f23")
        .set("--as-overlay", "rgba(0, 0, 0, 0.6)")
        .set("--as-border", "#232328")
        .set("--as-text", "#f4f4f5")
        .set("--as-muted", "#a1a1aa")
        .set("--as-heading", "#71717a")
        .set("--as-accent", "#2dd4bf")
        .set("--as-accent-soft", "rgba(45, 212, 191, 0.22)")
        .set("--as-topbar-bg", "#0b0b0e")
        .set("--as-sidebar-bg", "rgba(17, 17, 20, 0.94)")
        .set("--as-selected", "rgba(255, 255, 255, 0.08)")
        .set("--as-selected-text", "#ffffff")
        .set("--as-search-bg", "rgba(255, 255, 255, 0.05)")
        .set(
            "--as-font",
            "\"Instrument Sans\", -apple-system, system-ui, sans-serif",
        )
        .set("--as-font-size", "13px")
        .set("--as-radius", "7px")
}

const SORT: Icon = Icon(&["m3 16 4 4 4-4", "M7 20V4", "m21 8-4-4-4 4", "M17 4v16"]);
const COLUMNS: Icon = Icon(&[
    "M5 3h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2Z",
    "M9 3v18",
    "M15 3v18",
]);
const CHECK: Icon = Icon(&["M20 6 9 17l-5-5"]);
const SIDEBAR_KEY: &str = "drive.sidebar";

/// The layout this browser kept for `key`, or one tab at the Drive's root.
fn load_layout(key: &str) -> Workspace {
    let kept = storage_get(key)
        .and_then(|json| serde_json::from_str::<Workspace>(&json).ok())
        .map(Workspace::repaired);
    let mut ws = kept.unwrap_or_default();
    ws.panes.retain(|p| p.view.0 == TAB_KIND);
    let mut ws = ws.repaired();
    if ws.panes.is_empty() {
        ws = Workspace::new();
        let _ = ws.open(new_pane(home(), "Drive"), Target::Tab);
    }
    ws
}

fn home() -> At {
    At {
        place: Place::Drive(None),
        within: None,
    }
}

fn load_sidebar() -> SidebarState {
    let mut state = SidebarState::default();
    if let Some(kept) = storage_get(SIDEBAR_KEY) {
        let mut parts = kept.split(':');
        state.open = parts.next() != Some("0");
        state.width = parts
            .next()
            .and_then(|w| w.parse().ok())
            .unwrap_or(state.width);
        state.rail = match parts.next() {
            Some("1") => Some(true),
            Some("0") => Some(false),
            _ => None,
        };
    }
    state
}

/// What [`load_sidebar`] reads: open, its width, and folded or not (`-`:
/// by the window's width).
fn save_sidebar(st: &SidebarState) {
    let rail = st.rail.map_or("-", |on| if on { "1" } else { "0" });
    let kept = format!("{}:{}:{rail}", u8::from(st.open), st.width.round());
    storage_set(SIDEBAR_KEY, &kept);
}

/// A window too narrow for the sidebar, the files and their details side by
/// side: a tablet, half a screen. (A phone has a layout of its own.)
const NARROW: f64 = 1100.0;

pub fn narrow(shell: Shell) -> bool {
    let (width, _) = shell.viewport();
    width > 0.0 && width < NARROW
}

/// Open `at` in a new tab beside the active one.
pub fn open_tab(shell: Shell, at: At, title: &str) {
    shell.open(new_pane(at, title), Target::Tab);
}

/// Open `at` to the right of what is open, both in sight.
pub fn open_beside(shell: Shell, at: At, title: &str) {
    shell.open(new_pane(at, title), Target::Split(Side::Right));
}

#[component]
pub fn Browser() -> Element {
    let ctx = use_drive();
    // The space is the org this browser is in; the others the node keeps
    // can be switched to.
    let orgs = use_resource(|| async {
        get("/orgs".to_string())
            .await
            .and_then(|v| v["orgs"].as_array().cloned())
            .unwrap_or_default()
            .iter()
            .filter_map(|o| o.as_str().map(str::to_string))
            .collect::<Vec<String>>()
    });
    let space = ctx.org.clone();
    let mut list = orgs().unwrap_or_default();
    if !list.contains(&space) {
        list.push(space.clone());
    }
    let key = format!("drive.layout.{space}");
    let layout = use_signal(|| load_layout(&key));
    let store = use_hook(|| Store {
        layout,
        key: CopyValue::new(key.clone()),
    });
    let navs = use_context_provider(|| Navs::new(store));
    use_quick_look(navs);
    let carry = crate::carry::use_carry_provider();
    crate::select::use_pick_keys(navs, carry);
    // A phone's pill, round button and uploads (crate::mobile).
    let uploads = mobile::use_uploads_provider();
    crate::send::use_sending_provider();
    let shell_slot = use_hook(|| CopyValue::new(None::<Shell>));
    let naming = use_signal(|| None::<Naming>);
    let nav = navs.active();
    let destination = if (nav.query)().is_empty() {
        mobile::destination_of(&(nav.place)())
    } else {
        Some("search".to_string())
    };
    let edits = use_edits_provider();
    let offline = mobile::use_no_connection() && cfg!(feature = "mobile");
    let uploading = mobile::uploads_showing(uploads);
    let accessory = (uploading || offline || any_not_saved(edits)).then(|| {
        rsx! {
            if uploading {
                mobile::UploadAccessory {}
            } else if offline {
                mobile::NoConnection {}
            }
            NotSaved {}
        }
    });
    let kinds = use_hook(|| {
        TabKinds::new().with(
            TabKind::new(TAB_KIND, "Place", |ctx: TabCtx| {
                rsx! {
                    PlaceTab { pane: ctx.pane.id.0.clone(), active: ctx.active }
                }
            })
            .icon(icons::FOLDER),
        )
    });
    let theme = use_hook(theme);
    let sidebar_state = use_hook(load_sidebar);
    let switch = ctx.clone();
    rsx! {
        crate::carry::Carried {
            AppShell {
                layout,
                kinds,
                tabs: Tabs::Auto,
                theme,
                on_change: move |ws: Workspace| {
                    // The last tab closed: the Drive's root again.
                    if ws.panes.is_empty() {
                        let mut layout = store.layout;
                        let _ = layout.write().open(new_pane(home(), "Drive"), Target::Tab);
                    }
                    store.save();
                },
                on_new_tab: move |_| {
                    let mut layout = store.layout;
                    let _ = layout.write().open(new_pane(home(), "Drive"), Target::Tab);
                    store.save();
                },
                sidebar: rsx! {
                    DriveSidebar { space: space.clone(), spaces: list, on_space: move |s: String| switch.set_org(&s) }
                },
                sidebar_state,
                on_sidebar: move |st: SidebarState| {
                    save_sidebar(&st);
                },
                top_bar: rsx! {
                    DriveTopBar {}
                    MobileHost { shell_slot, naming }
                    crate::send::SendHost {}
                },
                destinations: mobile::destinations(),
                destination,
                on_destination: move |d: String| {
                    if let Some(sh) = *shell_slot.peek() {
                        mobile::go_destination(sh, navs.active_now(), &d);
                    }
                },
                action: mobile::new_action(shell_slot, naming),
                accessory,
            }
        }
    }
}

// ── a tab ───────────────────────────────────────────────────────────────

/// Whether the tab can show the folders above beside its files: in one, with
/// the room for them, and not over the results of a search.
fn columned(nav: Nav, narrow: bool) -> bool {
    !narrow && (nav.query)().is_empty() && crate::columns::has_columns(&(nav.place)())
}

/// One tab: its place, the inspector beside it, Quick Look over it.
#[component]
fn PlaceTab(pane: String, active: bool) -> Element {
    let navs = use_context::<Navs>();
    let nav = navs.get(&pane);
    use_context_provider(|| InTab(nav));
    let org = use_drive().org.clone();
    // A project another org shared is shown in its own org's registry.
    let view = (nav.within)().unwrap_or(org);
    let picked = (nav.selected)().is_some();
    let shell = use_shell();
    let phone = shell.form() == FormFactor::Phone;
    // The column beside a page with nothing to pick would stay empty.
    let details = picked || lists_files(&(nav.place)()) || !(nav.query)().is_empty();
    let columns = !phone && (nav.view)() == View::Columns && columned(nav, narrow(shell));
    // While many are picked, a phone keeps the details of one away.
    let one = picked && !crate::select::picking(nav);
    let class = format!(
        "tab{}{}{}",
        if columns { " columned" } else { "" },
        if details && nav.inspecting(narrow(shell)) {
            " inspecting"
        } else {
            ""
        },
        if picked { " picked" } else { "" }
    );
    rsx! {
        div { class: "{class}", "data-active-tab": if active { "1" } else { "0" },
            if columns {
                crate::columns::Above { key: "{view}", space: view.clone() }
            }
            crate::items::Scroller {
                if phone {
                    phone::Title { key: "{view}", space: view.clone() }
                }
                // Another org is another page: made afresh, not changed under it.
                {rsx! { Content { key: "{view}", space: view.clone() } }}
            }
            crate::together::PickBar { key: "{view}", space: view.clone() }
            if !phone {
                Inspector { key: "{view}", space: view.clone() }
            }
            if phone && active {
                mobile::InspectorSheet { nav, space: view.clone(), open: one && (nav.info)() }
            }
            Preview { key: "{view}", space: view.clone() }
            TabTitle { key: "{view}", pane: pane.clone(), space: view.clone() }
        }
    }
}

/// Keeps the tab's title (what its tab and the switcher show) as where it is.
#[component]
fn TabTitle(pane: String, space: String) -> Element {
    let nav = use_nav();
    let store = use_context::<Navs>().store;
    let crumbs = use_crumbs(&space, &(nav.place)());
    let title = crumbs.last().map(|c| c.0.clone()).unwrap_or_default();
    let up = crumbs.iter().rev().nth(1).and_then(|c| c.1.clone());
    use_effect(use_reactive!(|up| {
        let mut above = nav.up;
        if *above.peek() != up {
            above.set(up);
        }
    }));
    use_effect(use_reactive!(|(title, pane)| {
        let id = PaneId::new(pane.clone());
        let mut layout = store.layout;
        if layout.peek().pane(&id).is_some_and(|p| p.title != title) {
            if let Some(p) = layout.write().pane_mut(&id) {
                p.title = title.clone();
            }
            store.save();
        }
    }));
    rsx! {}
}

// ── where a place is ────────────────────────────────────────────────────

pub fn title_of(p: &Place) -> &'static str {
    match p {
        Place::Overview => "Overview",
        Place::Drive(_) | Place::Adopted(_) => "Drive",
        Place::Location { .. } | Place::Volume { .. } | Place::Computer(_) => "Computers",
        Place::Kind(_) => "Kind",
        Place::App(_) => "App",
        Place::AtRisk(_) => "At risk",
        Place::Projects => "Projects",
        Place::Project(_) => "Project",
        Place::AllOrgs => "All orgs",
        Place::Protection => "Protection",
        Place::Devices => "Devices & storage",
        Place::Links => "Links",
        Place::Sites => "Sites",
        Place::Inbox => "Inbox",
        Place::Calendar => "Calendar",
        Place::Notes | Place::Note(_) => "Notes",
        Place::Everything => "Raw documents",
        Place::Tag(_) => "Tag",
        Place::Tags => "Tags",
        Place::Rules => "Rules",
        Place::Rule(_) => "Rule",
    }
}

fn volume_crumbs(
    registry: &loro::LoroDoc,
    device: &str,
    root: &str,
    path: &str,
) -> Vec<(String, Option<Place>)> {
    let device_name = space::devices(registry)
        .into_iter()
        .find(|d| d.id == device)
        .map_or_else(|| device.to_string(), |d| d.name);
    let root_name = space::volumes(registry)
        .into_iter()
        .find(|v| v.device == device && v.mount == root)
        .map_or_else(|| crate::browse::disk_name(root), |v| v.name);
    crate::browse::volume_crumbs(device, root, path, &device_name, &root_name)
}

#[cfg(test)]
#[test]
fn volume_breadcrumbs_link_to_parents_on_the_same_device() {
    let registry = loro::LoroDoc::new();
    let crumbs = volume_crumbs(&registry, "device", "/mnt/media", "Music//Mixes");
    assert_eq!(
        crumbs,
        [
            ("device".into(), Some(Place::Computer("device".into()))),
            (
                "media".into(),
                Some(Place::Volume {
                    device: "device".into(),
                    root: "/mnt/media".into(),
                    path: "".into(),
                })
            ),
            (
                "Music".into(),
                Some(Place::Volume {
                    device: "device".into(),
                    root: "/mnt/media".into(),
                    path: "Music".into(),
                })
            ),
            (
                "Mixes".into(),
                Some(Place::Volume {
                    device: "device".into(),
                    root: "/mnt/media".into(),
                    path: "Music/Mixes".into(),
                })
            ),
        ]
    );
}

/// A computer's or a storage's name, by its id in the space.
fn machine_name(registry: &loro::LoroDoc, id: &str) -> String {
    let device = space::devices(registry).into_iter().find(|d| d.id == id);
    device.map_or_else(
        || {
            let storage = space::storages(registry).into_iter().find(|s| s.id == id);
            storage.map_or_else(|| "Computer".to_string(), |s| s.name)
        },
        |d| d.name,
    )
}

/// The path to a place, each step with where it goes (`None`: nowhere).
pub fn use_crumbs(space: &str, place: &Place) -> Vec<(String, Option<Place>)> {
    let files = use_doc(files_doc(space));
    let reg = use_doc(space_doc(space));
    let tag_doc = use_doc(spine::tags::tags_doc(space));
    let rules_doc = use_doc(drive_rules::doc::rules_doc(space));
    let spine_doc = use_doc(spine::SPINE);
    let note = use_doc(match place {
        Place::Note(id) => id.as_str(),
        _ => spine::SPINE,
    });
    match place {
        Place::Drive(folder) => {
            let f = files.loro();
            let mut crumbs = Vec::new();
            let mut c = folder.as_deref().and_then(tree::parse_id);
            while let Some(id) = c {
                if let Some(e) = tree::entry(&f, id) {
                    crumbs.push((e.name, Some(Place::Drive(Some(tree::id_string(id))))));
                }
                c = tree::parent_of(&f, id);
            }
            crumbs.push(("Drive".to_string(), Some(Place::Drive(None))));
            crumbs.reverse();
            crumbs
        }
        Place::Adopted(path) => {
            // Each step a tree folder where the tree has one, else the
            // adopted (or on-the-way) folder by its path.
            let f = files.loro();
            let all = drive_files::adopt::adoptions(&reg.loro());
            let mut crumbs = vec![("Drive".to_string(), Some(Place::Drive(None)))];
            let mut acc = String::new();
            for p in path.split('/').filter(|p| !p.is_empty()) {
                acc = drive_files::adopt::join(&acc, p);
                let tree_dir = match drive_files::adopt::place(&all, &acc) {
                    drive_files::adopt::Place::Inside { .. } => None,
                    _ => tree::resolve(&f, &acc).flatten().filter(|e| e.dir),
                };
                let to = match tree_dir {
                    Some(e) => Place::Drive(Some(tree::id_string(e.id))),
                    None => Place::Adopted(acc.clone()),
                };
                crumbs.push((p.to_string(), Some(to)));
            }
            crumbs
        }
        Place::Location { loc, path } => {
            let r = reg.loro();
            let Some(l) = space::locations(&r).into_iter().find(|x| &x.id == loc) else {
                return vec![("Computers".into(), None)];
            };
            let owner = if l.storage.is_empty() {
                &l.device
            } else {
                &l.storage
            };
            let mut crumbs = vec![
                (
                    machine_name(&r, owner),
                    Some(Place::Computer(owner.clone())),
                ),
                (
                    l.name.clone(),
                    Some(Place::Location {
                        loc: loc.clone(),
                        path: String::new(),
                    }),
                ),
            ];
            let mut acc = String::new();
            for p in path.split('/').filter(|p| !p.is_empty()) {
                acc = if acc.is_empty() {
                    p.to_string()
                } else {
                    format!("{acc}/{p}")
                };
                crumbs.push((
                    p.to_string(),
                    Some(Place::Location {
                        loc: loc.clone(),
                        path: acc.clone(),
                    }),
                ));
            }
            crumbs
        }
        Place::Volume { device, root, path } => volume_crumbs(&reg.loro(), device, root, path),
        Place::Computer(id) => vec![(machine_name(&reg.loro(), id), None)],
        Place::Project(id) => {
            let name = drive_files::projects::projects(&reg.loro())
                .into_iter()
                .find(|p| &p.id == id)
                .map_or_else(|| "Project".to_string(), |p| p.name);
            vec![("Projects".into(), Some(Place::Projects)), (name, None)]
        }
        Place::Tag(id) => {
            let lib = spine::tags::Library::load(&tag_doc.loro());
            let name = lib
                .get(id)
                .map_or_else(|| "Tag".to_string(), |t| t.name.clone());
            vec![("Tags".into(), Some(Place::Tags)), (name, None)]
        }
        Place::Rule(id) => {
            let name = drive_rules::doc::rule(&rules_doc.loro(), id)
                .map_or_else(|| "Rule".to_string(), |r| r.name);
            vec![("Rules".into(), Some(Place::Rules)), (name, None)]
        }
        Place::Note(_) => vec![
            ("Notes".into(), Some(Place::Notes)),
            (crate::notes::name_of(&note.loro()), None),
        ],
        Place::Kind(k) => {
            let kinds = Kinds::load(&spine_doc.loro());
            vec![(plural(&kinds.get(k).name), None)]
        }
        Place::App(a) => vec![(app_label(a), None)],
        Place::AtRisk(_) => vec![
            ("Protection".into(), Some(Place::Protection)),
            ("At risk".into(), None),
        ],
        other => vec![(title_of(other).to_string(), None)],
    }
}

/// The folders above where the crumbs lead, the nearest first, as a menu
/// where `e` was pressed.
pub fn path_menu(shell: Shell, nav: Nav, crumbs: &[(String, Option<Place>)], e: &MouseEvent) {
    let above = crumbs.split_last().map_or(&[][..], |(_, above)| above);
    if above.is_empty() {
        return;
    }
    let p = e.client_coordinates();
    let steps = above.iter().rev().cloned().map(|(name, to)| match to {
        Some(to) => {
            MenuItem::call(name, Callback::new(move |()| nav.go(to.clone()))).icon(icons::FOLDER)
        }
        None => MenuItem::note(name),
    });
    shell.menu(p.x.max(12.0) - 8.0, p.y + 16.0, steps.collect());
}

/// The top bar's lead: where the active tab is, each step a way back up.
/// Steps there is no room for are in a menu before the others. (A phone's:
/// crate::phone.)
#[component]
fn PlaceCrumbs(space: String) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let mut above = use_crumbs(&space, &(nav.place)());
    if !(nav.query)().is_empty() {
        above = vec![("Search".to_string(), None)];
    }
    let whole = above.clone();
    let room = if narrow(shell) { 2 } else { 4 };
    let shown = above.split_off(above.len().saturating_sub(room));
    let last = shown.len().saturating_sub(1);
    let behind = !above.is_empty();
    // Behind "…" are the steps not shown.
    let path = {
        let hidden = whole.len() - shown.len() + 1;
        move |e: MouseEvent| path_menu(shell, nav, &whole[..hidden.min(whole.len())], &e)
    };
    rsx! {
        div { class: "crumbs",
            if behind {
                button { class: "crumbmore", title: "Folders above", "aria-haspopup": "menu", onclick: path, "…" }
                span { class: "sep", "›" }
            }
            for (i , (name , p)) in shown.into_iter().enumerate() {
                Fragment { key: "{i}",
                    if i > 0 {
                        span { class: "sep", "›" }
                    }
                    match p {
                        Some(p) if i < last => rsx! {
                            Crumb { space: space.clone(), name, to: p }
                        },
                        _ => rsx! {
                            span { class: if i == last { "crumbtext here" } else { "crumbtext" }, title: "{name}", "{name}" }
                        },
                    }
                }
            }
        }
    }
}

/// A folder in the path: a press goes there, and it takes what is let go
/// on it.
#[component]
fn Crumb(space: String, name: String, to: Place) -> Element {
    let nav = use_nav();
    let carry = use_context::<Carry>();
    let lit = carry.lit(&space, &to);
    let over = to.clone();
    rsx! {
        button {
            class: if lit { "crumb into" } else { "crumb" },
            title: "{name}",
            onpointermove: move |_| carry.over(&space, &over),
            onclick: move |_| nav.go(to.clone()),
            "{name}"
        }
    }
}

/// Whether the place lists files (search, view and sort apply).
pub fn browsable(p: &Place) -> bool {
    matches!(
        p,
        Place::Drive(_)
            | Place::Adopted(_)
            | Place::Location { .. }
            | Place::Volume { .. }
            | Place::Kind(_)
            | Place::App(_)
            | Place::AtRisk(_)
            | Place::Project(_)
            | Place::Tag(_)
    )
}

/// Whether the place shows its files as a grid or a list (the view, the
/// order and the details column apply; a project's page is laid out by hand).
fn lists_files(p: &Place) -> bool {
    browsable(p) && !matches!(p, Place::Project(_))
}

// ── the top bar ─────────────────────────────────────────────────────────

/// Whether the node has not been heard from for a moment. A connection
/// that comes back at once (a page just opened, a node restarted) says
/// nothing.
fn use_away() -> bool {
    let online = (use_drive().status)() == Status::Online;
    let late = use_resource(use_reactive!(|online| async move {
        if !online {
            drive_dioxus::sleep(2_000).await;
        }
        !online
    }));
    !online && late().unwrap_or(false)
}

/// The connection: a quiet dot while there is one, said in a word when
/// there is not.
#[component]
fn Connection(away: bool) -> Element {
    rsx! {
        span {
            class: if away { "conn away" } else { "conn" },
            role: "status",
            title: if away { "Offline. What you change is kept on this device." } else { "Connected" },
            i {}
            if away {
                "Offline"
            }
        }
    }
}

/// The search field, with a way to clear it once something is typed.
#[component]
fn SearchBox() -> Element {
    let mut nav = use_nav();
    let typed = (nav.query)();
    let mut clear = move || {
        nav.query.set(String::new());
        nav.selected.set(None);
    };
    rsx! {
        div {
            class: "searchbox",
            onkeydown: move |e: KeyboardEvent| {
                if e.key().to_string() == "Escape" && !nav.query.peek().is_empty() {
                    e.stop_propagation();
                    clear();
                }
            },
            SearchField {
                value: typed.clone(),
                placeholder: "Search",
                on_input: move |v: String| {
                    nav.query.set(v);
                    nav.selected.set(None);
                },
            }
            if !typed.is_empty() {
                button {
                    class: "clear",
                    title: "Clear",
                    "aria-label": "Clear search",
                    onclick: move |_| clear(),
                    IconView { icon: icons::X, size: 14.0 }
                }
            }
        }
    }
}

#[component]
fn DriveTopBar() -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let org = use_drive().org.clone();
    let spine_doc = use_doc(spine::SPINE);
    let away = use_away();
    let place = (nav.place)();
    let space = (nav.within)().unwrap_or(org);
    let searching = !(nav.query)().is_empty();
    let searches = browsable(&place) || place == Place::Overview || searching;
    // Over an open file these would change the list behind it.
    let lists = (lists_files(&place) || searching) && !(nav.preview)();
    let narrow = narrow(shell);
    let can_columns = columned(nav, narrow);
    let phone = shell.form() == FormFactor::Phone;
    let grid = (nav.view)().is_grid(phone, || crate::items::mostly_pictures(&nav.visible.read()));
    let columns = can_columns && (nav.view)() == View::Columns;
    let inspecting = nav.inspecting(narrow);
    let (sort, desc) = (nav.sort)();
    let sort_menu = move |x: f64, y: f64| {
        let row = |label: &str, by: Sort, largest_first: bool| {
            // Picked again, it turns round.
            let (next, label) = if by == sort {
                let arrow = if desc { "↓" } else { "↑" };
                ((by, !desc), format!("{label} {arrow}"))
            } else {
                ((by, largest_first), label.to_string())
            };
            MenuItem::call(label, Callback::new(move |()| nav.set_sort(next))).checked(by == sort)
        };
        let mut rows = vec![
            row("Name", Sort::Name, false),
            row("Kind", Sort::Kind, false),
            row("Size", Sort::Size, true),
            row("Modified", Sort::Modified, true),
        ];
        if !crate::select::listed(nav).is_empty() && !nav.picked.peek().choosing() {
            let choose = Callback::new(move |()| crate::select::choose(nav, None));
            rows.push(MenuItem::separator());
            rows.push(MenuItem::call("Select", choose));
        }
        shell.menu((x - 150.0).max(4.0), y + 16.0, rows);
    };
    if shell.form() == FormFactor::Phone {
        return rsx! {
            phone::Bar {
                space,
                tools: rsx! {
                    if lists {
                        phone::Tool {
                            icon: if grid { icons::LIST } else { icons::GRID },
                            label: if grid { "List" } else { "Grid" },
                            onpress: move |_| nav.set_view(if grid { View::List } else { View::Grid }),
                        }
                        phone::Tool {
                            icon: SORT,
                            label: "Sort",
                            onpress: move |e: MouseEvent| {
                                let p = e.client_coordinates();
                                sort_menu(p.x, p.y);
                            },
                        }
                    }
                },
                search: (searching || place == Place::Overview).then(|| rsx! {
                    SearchBox {}
                }),
                // Its bar has no room for the connection: under it.
                under: away.then(|| rsx! {
                    div { class: "phonetop", Connection { away } }
                }),
            }
        };
    }
    let up = (nav.up)().filter(|_| !searching);
    let can_back = nav.can_step(false) || up.is_some();
    let sort_button = rsx! {
        div {
            class: "tbwrap",
            onclick: move |e: MouseEvent| {
                let p = e.client_coordinates();
                sort_menu(p.x, p.y);
            },
            ToolbarButton { icon: SORT, label: "Sort", on_press: move |()| {} }
        }
    };
    rsx! {
        TopBar {
            lead: rsx! {
                // One Back everywhere: a chevron, as in the family's other
                // apps (app-shell's own is an arrow).
                BarButton { icon: phone::BACK, label: "Back", disabled: !can_back, on_press: move |()| nav.back_or_up() }
                BarButton { icon: icons::CHEVRON_RIGHT, label: "Forward", disabled: !nav.can_step(true), on_press: move |()| nav.step(true) }
                // Another org is another page: made afresh, not changed under it.
                {rsx! { PlaceCrumbs { key: "{space}", space: space.clone() } }}
            },
            search: searches.then(|| rsx! {
                SearchBox {}
            }),
            actions: rsx! {
                if lists {
                    ToolbarGroup {
                        ToolbarButton { icon: icons::GRID, label: "Grid", active: grid, on_press: move |()| nav.set_view(View::Grid) }
                        ToolbarButton { icon: icons::LIST, label: "List", active: !grid && !columns, on_press: move |()| nav.set_view(View::List) }
                        if can_columns {
                            ToolbarButton { icon: COLUMNS, label: "Columns", active: columns, on_press: move |()| nav.set_view(View::Columns) }
                        }
                    }
                    {sort_button}
                    ToolbarButton {
                        icon: icons::PANEL_RIGHT,
                        label: "Details",
                        active: inspecting,
                        on_press: move |()| nav.set_inspecting(narrow, !inspecting),
                    }
                }
                div { class: "who",
                    Connection { away }
                    Avatars { doc: spine_doc.clone() }
                }
            },
        }
    }
}

// ── the sidebar ─────────────────────────────────────────────────────────

/// The kinds shown in the sidebar, in order.
const SIDEBAR_KINDS: [&str; 7] = [
    "audio",
    "instrument",
    "project",
    "chart",
    "video",
    "image",
    "document",
];

/// A place in the sidebar: a Spacedrive icon (or a tag's colour), its
/// name, a note or a count, whether its computer is on. A press goes there
/// in this tab; ⌘/Ctrl or the middle button opens it in a new tab, and the
/// context menu offers both.
#[component]
pub fn PlaceRow(
    at: At,
    label: String,
    /// An icon of the set (`Folder`, `Laptop`, …).
    icon: Option<String>,
    /// A drawn icon in place of one of the set.
    glyph: Option<Icon>,
    /// A tag's colour (a dot instead of an icon).
    color: Option<String>,
    note: Option<String>,
    /// Whether the place's computer is on (a dot).
    live: Option<bool>,
    #[props(default)] depth: usize,
    title: Option<String>,
) -> Element {
    let shell = use_shell();
    let nav = use_nav();
    let rail = use_sidebar_mode() == SidebarMode::Rail;
    let on = *nav.within.read() == at.within && {
        let now = nav.place.read();
        // The rail has one icon for every tag.
        at.place.holds(&now) || (rail && at.place == Place::Tags && matches!(*now, Place::Tag(_)))
    };
    let go = {
        let at = at.clone();
        move || match &at.within {
            Some(org) => nav.go_in(org, at.place.clone()),
            None => nav.go_home(at.place.clone()),
        }
    };
    let tab = {
        let (at, label) = (at.clone(), label.clone());
        move || open_tab(shell, at.clone(), &label)
    };
    // The rail is a column of icons: what is inside a computer, and the tags,
    // have a page of their own to press through to.
    if rail && (depth > 0 || color.is_some()) {
        return rsx! {};
    }
    let pad = if rail { 0 } else { 8 + depth * 14 };
    // The Drive takes what is let go on it.
    let carry = use_context::<Carry>();
    let org = use_drive().org.clone();
    let lit = at.within.is_none() && carry.lit(&org, &at.place);
    let over = at.clone();
    let class = format!(
        "as-sidebar-item drive-row{}{}{}",
        if on { " on" } else { " as-hov" },
        if rail { " rail" } else { "" },
        if lit { " into" } else { "" }
    );
    let title = if rail {
        label.clone()
    } else {
        title.unwrap_or_default()
    };
    // Projects have the same few icons: on the rail their letters tell them apart.
    let letters = (rail && matches!(at.place, Place::Project(_))).then(|| letters(&label));
    rsx! {
        div {
            class: "{class}",
            role: "button",
            tabindex: "0",
            "aria-label": "{label}",
            "aria-current": if on { "page" } else { "false" },
            title: "{title}",
            style: "padding-left: {pad}px;",
            onpointermove: move |_| {
                if over.within.is_none() {
                    carry.over(&org, &over.place);
                }
            },
            onkeydown: {
                let go = go.clone();
                move |e: KeyboardEvent| {
                    if matches!(e.key().to_string().as_str(), "Enter" | " ") {
                        e.prevent_default();
                        shell.set_drawer(false);
                        go();
                    }
                }
            },
            onclick: {
                let (go, tab) = (go.clone(), tab.clone());
                move |e: MouseEvent| {
                    shell.set_drawer(false);
                    let m = e.modifiers();
                    if m.meta() || m.ctrl() {
                        tab();
                    } else {
                        go();
                    }
                }
            },
            onmousedown: move |e: MouseEvent| {
                // The middle button: no autoscroll, a tab on release.
                if e.trigger_button() == Some(dioxus::html::input_data::MouseButton::Auxiliary) {
                    e.prevent_default();
                }
            },
            onauxclick: {
                let tab = tab.clone();
                move |e: PointerEvent| {
                    if e.trigger_button() == Some(dioxus::html::input_data::MouseButton::Auxiliary) {
                        e.prevent_default();
                        shell.set_drawer(false);
                        tab();
                    }
                }
            },
            oncontextmenu: {
                let (go, tab) = (go.clone(), tab.clone());
                move |e: MouseEvent| {
                    e.prevent_default();
                    let p = e.client_coordinates();
                    let (go, tab) = (go.clone(), tab.clone());
                    shell.menu(
                        p.x,
                        p.y,
                        vec![
                            MenuItem::call(
                                    "Open",
                                    Callback::new(move |()| {
                                        shell.set_drawer(false);
                                        go();
                                    }),
                                )
                                .icon(icons::FOLDER),
                            MenuItem::call(
                                    "Open in new tab",
                                    Callback::new(move |()| {
                                        shell.set_drawer(false);
                                        tab();
                                    }),
                                )
                                .icon(icons::PLUS),
                        ],
                    );
                }
            },
            if let Some(c) = color {
                span { class: "tagdot", style: "--tag: {c}" }
            } else if let Some(l) = letters {
                span { class: "letters", "{l}" }
            } else if let Some(icon) = glyph {
                IconView { icon, size: 18.0 }
            } else if let Some(ic) = icon {
                img { class: "sicon", src: crate::browser::icon(&ic), alt: "", draggable: false }
            }
            if !rail {
                span { class: "slabel", "{label}" }
                if let Some(n) = note.filter(|n| !n.is_empty()) {
                    span { class: "snote", "{n}" }
                }
            }
            if let Some(live) = live {
                span { class: if live { "dot on" } else { "dot" } }
            }
        }
    }
}

/// The letters a project goes by where there is no room for its name: the
/// first of its first two words, or two of its only one.
fn letters(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let picked: String = match words.as_slice() {
        [] => "?".to_string(),
        [one] => one.chars().take(2).collect(),
        [a, b, ..] => a.chars().take(1).chain(b.chars().take(1)).collect(),
    };
    picked.to_uppercase()
}

#[cfg(test)]
#[test]
fn a_projects_letters_come_from_its_words() {
    assert_eq!(letters("Paper Boats (demos)"), "PB");
    assert_eq!(letters("Lessons"), "LE");
    assert_eq!(letters("  –  "), "?");
    assert_eq!(letters("été 2026"), "É2");
}

/// The icon of a storage, by what it is.
pub fn storage_icon(scheme: &str) -> &'static str {
    match scheme {
        "s3" => "Drive-AmazonS3",
        "webdav" => "Drive-DAV",
        _ => "HDD",
    }
}

fn here(place: Place) -> At {
    At {
        place,
        within: None,
    }
}

#[component]
fn DriveSidebar(space: String, spaces: Vec<String>, on_space: EventHandler<String>) -> Element {
    let nav = use_nav();
    let shell = use_shell();
    let reg = use_doc(space_doc(&space));
    let spine_doc = use_doc(spine::SPINE);
    let docs = use_docs("");
    let r = reg.loro();
    let devices = space::devices(&r);
    let locations = space::locations(&r);
    let storages = space::storages(&r);
    let up = online(&reg);
    let status = (use_drive().status)();
    let kinds = Kinds::load(&spine_doc.loro());
    let projects = drive_files::projects::projects(&r);
    let rail = use_sidebar_mode() == SidebarMode::Rail;
    let mut new_project = use_signal(String::new);
    let mut apps: Vec<String> = docs()
        .iter()
        .filter_map(|d| d.id.split(':').next().map(str::to_string))
        .filter(|a| a != "drive")
        .collect();
    apps.sort();
    apps.dedup();
    let org_name = phone::org_label(&space);
    let detail = if spaces.len() > 1 {
        format!("Drive · {} orgs", spaces.len())
    } else {
        "Drive".to_string()
    };
    let switch_menu = {
        let (spaces, space) = (spaces.clone(), space.clone());
        move |x: f64, y: f64| {
            let mut items: Vec<MenuItem> = spaces
                .iter()
                .map(|sp| {
                    let s2 = sp.clone();
                    let item = MenuItem::call(
                        phone::org_label(sp),
                        Callback::new(move |()| on_space.call(s2.clone())),
                    );
                    if *sp == space { item.icon(CHECK) } else { item }
                })
                .collect();
            items.push(MenuItem::separator());
            items.push(
                MenuItem::call(
                    "All orgs",
                    Callback::new(move |()| {
                        shell.set_drawer(false);
                        nav.go_home(Place::AllOrgs);
                    }),
                )
                .icon(icons::LAYERS),
            );
            shell.menu(x, y, items);
        }
    };
    rsx! {
        Sidebar {
            header: rsx! {
                div {
                    onclick: move |e: MouseEvent| {
                        let p = e.client_coordinates();
                        switch_menu(p.x.min(40.0), p.y + 20.0);
                    },
                    SidebarSwitcher { title: org_name.clone(), detail, on_press: move |()| {} }
                }
            },
            SidebarSection { title: "Favorites",
                PlaceRow { at: here(Place::Overview), label: "Overview", icon: "Globe" }
                PlaceRow { at: here(Place::Drive(None)), label: "Drive", icon: "Home" }
                if spaces.len() > 1 {
                    PlaceRow { at: here(Place::AllOrgs), label: "All orgs", icon: "Devices" }
                }
            }
            SidebarSection { title: "Projects",
                PlaceRow { at: here(Place::Projects), label: "All projects", icon: "Package" }
                for p in projects.iter() {
                    PlaceRow { key: "{p.id}", at: here(Place::Project(p.id.clone())), label: p.name.clone(), icon: project_icon(&p.kind) }
                }
                SharedWithUs { org: space.clone() }
                if !rail {
                    input {
                        class: "sidenew",
                        placeholder: "+ New project",
                        value: "{new_project}",
                        oninput: move |e| new_project.set(e.value()),
                        onkeydown: {
                            let reg = reg.clone();
                            move |e: KeyboardEvent| {
                                let name = new_project().trim().to_string();
                                if e.key().to_string() == "Enter" && !name.is_empty() {
                                    let id = reg.edit(|d| drive_files::projects::add_project(d, &name, "Project").ok());
                                    new_project.set(String::new());
                                    if let Some(id) = id {
                                        nav.go_home(Place::Project(id));
                                    }
                                }
                            }
                        },
                    }
                }
            }
            if !devices.is_empty() {
                SidebarSection { title: "Computers",
                    for d in devices.iter() {
                        {
                            let locs: Vec<&space::Location> = locations.iter().filter(|l| l.device == d.id && l.storage.is_empty()).collect();
                            let out = sign_in(&reg, status, &up, &d.id).filter(|s| matches!(s, SignIn::Ended(_)));
                            rsx! {
                                Fragment { key: "{d.id}",
                                    PlaceRow {
                                        at: here(Place::Computer(d.id.clone())),
                                        label: d.name.clone(),
                                        icon: device_icon(d),
                                        note: out.map(|_| "signed out".to_string()),
                                        title: out.map(sign_in_words),
                                        live: up.contains(&d.id),
                                    }
                                    for l in locs {
                                        PlaceRow {
                                            key: "{l.id}",
                                            at: here(Place::Location { loc: l.id.clone(), path: String::new() }),
                                            label: l.name.clone(),
                                            icon: if l.mirror_of.is_empty() { "Location" } else { "LocationReplica" },
                                            depth: 1,
                                        }
                                    }
                                    if !rail {
                                        crate::browse::DeviceVolumes { space: space.clone(), device: d.id.clone(), live: up.contains(&d.id) }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if !storages.is_empty() {
                SidebarSection { title: "Storages",
                    for st in storages.iter() {
                        {
                            let locs: Vec<&space::Location> = locations.iter().filter(|l| l.storage == st.id).collect();
                            rsx! {
                                Fragment { key: "{st.id}",
                                    PlaceRow { at: here(Place::Computer(st.id.clone())), label: st.name.clone(), icon: storage_icon(&st.scheme), live: up.contains(&st.device) }
                                    for l in locs {
                                        PlaceRow {
                                            key: "{l.id}",
                                            at: here(Place::Location { loc: l.id.clone(), path: String::new() }),
                                            label: l.name.clone(),
                                            icon: "LocationReplica",
                                            depth: 1,
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            SidebarSection { title: "Kinds",
                for k in SIDEBAR_KINDS {
                    {
                        let kind = kinds.get(k);
                        rsx! {
                            PlaceRow { key: "{k}", at: here(Place::Kind(k.into())), label: plural(&kind.name), icon: kind.icon.clone() }
                        }
                    }
                }
            }
            if rail {
                PlaceRow { at: here(Place::Tags), label: "Tags", glyph: icons::TAG }
            } else {
                crate::tags::SidebarTags { space: space.clone() }
            }
            if !apps.is_empty() {
                SidebarSection { title: "Apps",
                    for a in apps {
                        PlaceRow { key: "{a}", at: here(Place::App(a.clone())), label: app_label(&a), icon: "Widget" }
                    }
                }
            }
            SidebarSection { title: "Planner",
                PlaceRow { at: here(Place::Inbox), label: "Inbox", icon: "Document" }
                PlaceRow { at: here(Place::Calendar), label: "Calendar", icon: "Book" }
                PlaceRow { at: here(Place::Notes), label: "Notes", icon: "Text_txt" }
            }
            SidebarSection { title: "Manage",
                PlaceRow { at: here(Place::Protection), label: "Protection", icon: "Lock" }
                PlaceRow { at: here(Place::Devices), label: "Devices & storage", icon: "Devices" }
                PlaceRow { at: here(Place::Links), label: "Links", icon: "Node" }
                PlaceRow { at: here(Place::Sites), label: "Sites", icon: "Globe" }
                crate::rules::SidebarRules {}
                if (nav.debug)() {
                    PlaceRow { at: here(Place::Everything), label: "Raw documents", icon: "Database" }
                }
            }
        }
    }
}

/// Projects other orgs have shared with this one.
#[component]
fn SharedWithUs(org: String) -> Element {
    let o = org.clone();
    let shared = use_resource(use_reactive!(|o| async move {
        get(format!("/shared?org={}", crate::browser::enc(&o)))
            .await
            .and_then(|v| v["shared"].as_array().cloned())
            .unwrap_or_default()
    }));
    let list = shared().unwrap_or_default();
    rsx! {
        for x in list {
            {
                let owner = s(&x, "org");
                let p = &x["project"];
                let (id, name, kind) = (s(p, "id"), s(p, "name"), s(p, "kind"));
                rsx! {
                    PlaceRow {
                        key: "{owner}/{id}",
                        at: At { place: Place::Project(id.clone()), within: Some(owner.clone()) },
                        label: name,
                        icon: project_icon(&kind),
                        note: owner.clone(),
                        title: "Shared by {owner}",
                    }
                }
            }
        }
    }
}
