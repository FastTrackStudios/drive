//! Where each tab is: its place, its history, what is picked in it, how it
//! shows it. Every tab of the window has a [`Nav`] of its own; the sidebar
//! and the top bar act on the active tab's.
//!
//! A tab's place, view and history are written into its pane (`Pane::state`), so the
//! layout saved in the browser opens every tab where it was.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use app_shell::{Pane, PaneId, Workspace};
use dioxus::prelude::*;
use serde::{Deserialize, Serialize};

use crate::browser::Item;
use crate::items::PageBox;
use crate::select::Picked;

/// Where the browser is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Place {
    Overview,
    /// The space's synced tree, at a folder (`None`: its root).
    Drive(Option<String>),
    /// A folder of the Drive tree by its path, where adoptions put one
    /// (docs/adopt.md): an adopted folder, a folder inside it, or a folder
    /// only on the way to adoptions.
    Adopted(String),
    /// A location's index, at a path inside it.
    Location {
        loc: String,
        path: String,
    },
    /// One computer, or one storage: its folders and its disks (its id in
    /// the space).
    Computer(String),
    /// A folder on a computer's disk, browsed live (`crate::browse`).
    Volume {
        device: String,
        root: String,
        path: String,
    },
    /// Every file of a kind, on every computer.
    Kind(String),
    /// An app's documents.
    App(String),
    /// The files short of copies: those a policy finds, those of a place
    /// (by the one's or the other's id), or all of them (empty).
    AtRisk(String),
    /// Every project, this org's and those shared with it.
    Projects,
    /// A project: its parts, wherever they are, and its documents.
    Project(String),
    /// Every org you are in, at a glance.
    AllOrgs,
    Protection,
    Devices,
    /// Every link that is out (`crate::links`).
    Links,
    /// Static sites built from folders.
    Sites,
    Inbox,
    Calendar,
    Notes,
    /// One note, open: its document.
    Note(String),
    Everything,
    /// Everything carrying a tag (or a tag under it).
    Tag(String),
    /// The tag manager.
    Tags,
    /// File rules (docs/rules.md).
    Rules,
    /// One rule: what it would do, what it did, its editor.
    Rule(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum View {
    /// Nobody chose: what suits the screen and what is listed
    /// ([`View::is_grid`]).
    Auto,
    Grid,
    List,
    /// A list with the folders above beside it ([`crate::columns`]); where
    /// there is no room or no folder above, a list.
    Columns,
}

impl View {
    /// Whether files show as a grid. Unless somebody chose, a phone has room
    /// for names in a list, and photos are looked at, not read.
    pub fn is_grid(self, phone: bool, photos: impl FnOnce() -> bool) -> bool {
        match self {
            View::Auto => !phone || photos(),
            View::Grid => true,
            View::List | View::Columns => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum Sort {
    Name,
    Kind,
    Size,
    Modified,
}

impl Place {
    /// Whether the sidebar's row for this place is the one for being at
    /// `now`: the place itself, or a folder, a note or a rule in it.
    pub fn holds(&self, now: &Place) -> bool {
        match (self, now) {
            (Place::Location { loc, .. }, Place::Location { loc: at, .. }) => loc == at,
            (
                Place::Volume { device, root, .. },
                Place::Volume {
                    device: at,
                    root: on,
                    ..
                },
            ) => device == at && root == on,
            (Place::Drive(None), Place::Drive(_) | Place::Adopted(_))
            | (Place::Rules, Place::Rule(_))
            | (Place::Notes, Place::Note(_))
            | (Place::Protection, Place::AtRisk(_)) => true,
            _ => self == now,
        }
    }
}

/// A place in an org: `within` names another org whose project (shared
/// with this one) is being viewed; `None`: this org.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct At {
    pub place: Place,
    pub within: Option<String>,
}

/// What a tab keeps in its pane: where it is and how it shows it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TabState {
    pub at: At,
    pub view: View,
    pub sort: (Sort, bool),
    /// Where Back and Forward lead, the nearest last ([`Trail`]).
    #[serde(default, deserialize_with = "steps_known")]
    pub back: Trail,
    #[serde(default, deserialize_with = "steps_known")]
    pub fwd: Trail,
}

/// Places a tab was at, and how far each page was scrolled.
type Trail = Vec<(At, f64)>;

/// How many steps each way a tab keeps when the window closes.
const KEPT_STEPS: usize = 20;

/// The nearest steps of a trail.
fn nearest(trail: &Trail) -> Trail {
    trail[trail.len().saturating_sub(KEPT_STEPS)..].to_vec()
}

/// A kept trail. A step this version cannot read (another version of the app
/// wrote it) is left out, and the tab still opens where it was.
fn steps_known<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Trail, D::Error> {
    let steps = Vec::<serde_json::Value>::deserialize(d)?;
    let known = steps
        .into_iter()
        .filter_map(|s| serde_json::from_value(s).ok());
    Ok(known.collect())
}

impl Default for TabState {
    fn default() -> Self {
        Self {
            at: At {
                place: Place::Drive(None),
                within: None,
            },
            view: View::Auto,
            sort: (Sort::Name, false),
            back: Trail::new(),
            fwd: Trail::new(),
        }
    }
}

impl TabState {
    pub fn parse(state: &str) -> Self {
        serde_json::from_str(state).unwrap_or_default()
    }

    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// The window's layout, and where it is kept (the browser's storage, per
/// org).
#[derive(Clone, Copy)]
pub struct Store {
    pub layout: Signal<Workspace>,
    pub key: CopyValue<String>,
}

impl Store {
    pub fn save(&self) {
        let json = serde_json::to_string(&*self.layout.peek()).unwrap_or_default();
        storage_set(&self.key.peek(), &json);
    }
}

pub fn storage_get(key: &str) -> Option<String> {
    drive_dioxus::env::get(key)
}

pub fn storage_set(key: &str, value: &str) {
    drive_dioxus::env::set(key, value);
}

/// One tab's navigation.
#[derive(Clone, Copy)]
pub struct Nav {
    /// The tab's pane.
    pub pane: CopyValue<String>,
    store: Store,
    pub place: Signal<Place>,
    back: Signal<Trail>,
    fwd: Signal<Trail>,
    pub selected: Signal<Option<Item>>,
    /// Everything picked, when it is more than that one (crate::select).
    pub picked: Signal<Picked>,
    pub query: Signal<String>,
    pub view: Signal<View>,
    pub sort: Signal<(Sort, bool)>,
    /// The details column beside the files, in a wide window and in a
    /// narrow one ([`Nav::inspecting`]); shared by every tab.
    details: (Signal<bool>, Signal<bool>),
    /// The place its own place is in, to go up to ([`crate::shell`] says).
    pub up: Signal<Option<Place>>,
    /// The picked file, full screen.
    pub preview: Signal<bool>,
    /// The items on screen, in their order (what the arrow keys walk).
    pub visible: CopyValue<Rc<Vec<Item>>>,
    /// The click that opened the folder it is in ([`crate::select`]).
    pub went: CopyValue<Option<crate::select::Click>>,
    /// The box its page scrolls in.
    pub page: PageBox,
    /// The picked item's details are asked for (a phone: they are a sheet).
    pub info: Signal<bool>,
    /// Shared by every tab: the Raw documents place shows.
    pub debug: Signal<bool>,
    /// Another org whose project (shared with this one) is being viewed;
    /// `None`: this org.
    pub within: Signal<Option<String>>,
}

impl Nav {
    fn new(pane: &str, state: TabState, navs: &Navs) -> Nav {
        let (store, debug, owner) = (navs.store, navs.debug, navs.owner);
        Nav {
            pane: CopyValue::new_in_scope(pane.to_string(), owner),
            went: CopyValue::new_in_scope(None, owner),
            store,
            place: Signal::new_in_scope(state.at.place, owner),
            back: Signal::new_in_scope(state.back, owner),
            fwd: Signal::new_in_scope(state.fwd, owner),
            selected: Signal::new_in_scope(None, owner),
            picked: Signal::new_in_scope(Picked::default(), owner),
            query: Signal::new_in_scope(String::new(), owner),
            view: Signal::new_in_scope(state.view, owner),
            sort: Signal::new_in_scope(state.sort, owner),
            details: navs.details,
            up: Signal::new_in_scope(None, owner),
            preview: Signal::new_in_scope(false, owner),
            visible: CopyValue::new_in_scope(Rc::default(), owner),
            page: PageBox::new(owner),
            info: Signal::new_in_scope(false, owner),
            debug,
            within: Signal::new_in_scope(state.at.within, owner),
        }
    }

    /// Where the tab is now.
    pub fn at(&self) -> At {
        At {
            place: self.place.peek().clone(),
            within: self.within.peek().clone(),
        }
    }

    /// What the tab keeps, as it is now.
    pub fn state(&self) -> TabState {
        TabState {
            at: self.at(),
            view: *self.view.peek(),
            sort: *self.sort.peek(),
            back: nearest(&self.back.peek()),
            fwd: nearest(&self.fwd.peek()),
        }
    }

    /// Write the tab's state into its pane and keep the layout.
    pub fn remember(&self) {
        let id = PaneId::new(self.pane.peek().clone());
        let state = self.state().encode();
        let mut layout = self.store.layout;
        let changed = layout.peek().pane(&id).is_some_and(|p| p.state != state);
        if changed {
            if let Some(p) = layout.write().pane_mut(&id) {
                p.state = state;
            }
            self.store.save();
        }
    }

    fn arrive(mut self, to: At) {
        let here = self.at();
        if here != to {
            self.back.write().push((here, self.page.top()));
            self.fwd.write().clear();
            self.page.arrive(0.0);
            if *self.place.peek() != to.place {
                self.place.set(to.place);
            }
            if *self.within.peek() != to.within {
                self.within.set(to.within);
            }
        }
        crate::select::clear(self);
        self.preview.set(false);
        self.info.set(false);
        if !self.query.peek().is_empty() {
            self.query.set(String::new());
        }
        self.remember();
    }

    /// Go somewhere in the org the tab is in. The list of projects is this
    /// org's own, with what others share in it: there is none inside another
    /// org's project.
    pub fn go(self, p: Place) {
        let within = self.within.peek().clone();
        let within = within.filter(|_| p != Place::Projects);
        self.arrive(At { place: p, within });
    }

    /// Go somewhere in this org (the sidebar: leaves any other org's project).
    pub fn go_home(self, p: Place) {
        self.arrive(At {
            place: p,
            within: None,
        });
    }

    /// Go somewhere in another org (a project it shared with this one);
    /// moving around inside it (its parts, their folders) stays there.
    pub fn go_in(self, org: &str, p: Place) {
        self.arrive(At {
            place: p,
            within: Some(org.to_string()),
        });
    }

    /// Whether the details column shows: beside the files of a wide window
    /// until it is closed, in a narrow one only once it is asked for.
    pub fn inspecting(&self, narrow: bool) -> bool {
        if narrow {
            (self.details.1)()
        } else {
            (self.details.0)()
        }
    }

    pub fn set_inspecting(mut self, narrow: bool, on: bool) {
        if narrow {
            self.details.1.set(on);
        } else {
            self.details.0.set(on);
            storage_set(DETAILS_KEY, if on { "1" } else { "0" });
        }
    }

    pub fn can_step(&self, forward: bool) -> bool {
        if forward {
            !self.fwd.read().is_empty()
        } else {
            self.looking() || !self.back.read().is_empty()
        }
    }

    pub fn step(mut self, forward: bool) {
        // Back from an open file is the page it was opened on.
        if !forward && self.looking() {
            crate::look::close(self);
            return;
        }
        let (mut from, mut to) = if forward {
            (self.fwd, self.back)
        } else {
            (self.back, self.fwd)
        };
        let Some((next, top)) = from.write().pop() else {
            return;
        };
        to.write().push((self.at(), self.page.top()));
        self.page.arrive(top);
        self.place.set(next.place);
        self.within.set(next.within);
        crate::select::clear(self);
        self.preview.set(false);
        self.info.set(false);
        self.remember();
    }

    /// Back to `p` when it was there just before, else there like anywhere:
    /// a way back that stepping back again does not undo.
    pub fn back_to(self, p: Place) {
        let came_from = self.back.peek().last().map(|(at, _)| at.place.clone());
        if came_from.as_ref() == Some(&p) {
            self.step(false);
        } else {
            self.go(p);
        }
    }

    /// Where Back leads: where it was, or with nowhere it came from the
    /// place its own is in.
    pub fn behind(&self) -> Option<At> {
        let was = self.back.read().last().map(|(at, _)| at.clone());
        was.or_else(|| {
            let within = (self.within)();
            (self.up)().map(|place| At { place, within })
        })
    }

    /// Back, to [`Self::behind`].
    pub fn back_or_up(self) {
        let up = self.up.peek().clone();
        match up {
            Some(up) if !self.can_step(false) => self.go(up),
            _ => self.step(false),
        }
    }

    /// Whether a file is open over the page.
    pub fn looking(&self) -> bool {
        (self.preview)() && self.selected.read().is_some()
    }

    pub fn set_view(mut self, v: View) {
        self.view.set(v);
        self.remember();
    }

    pub fn set_sort(mut self, s: (Sort, bool)) {
        self.sort.set(s);
        self.remember();
    }
}

/// Every tab's [`Nav`], made when a tab is first drawn and kept for the
/// window's life (a reopened tab comes back where it was).
#[derive(Clone, Copy)]
pub struct Navs {
    pub store: Store,
    map: CopyValue<HashMap<String, Nav>>,
    owner: ScopeId,
    debug: Signal<bool>,
    /// [`Nav::inspecting`]: in a wide window (kept in the browser), in a
    /// narrow one.
    details: (Signal<bool>, Signal<bool>),
}

/// Whether the details column was closed in a wide window.
const DETAILS_KEY: &str = "drive.details";

impl Navs {
    pub fn new(store: Store) -> Navs {
        Navs {
            store,
            map: CopyValue::new(HashMap::new()),
            owner: dioxus::core::current_scope_id(),
            debug: Signal::new(false),
            details: (
                Signal::new(storage_get(DETAILS_KEY).as_deref() != Some("0")),
                Signal::new(false),
            ),
        }
    }

    /// The tab `pane`'s navigation (made from its pane's state the first time).
    pub fn get(&self, pane: &str) -> Nav {
        if let Some(n) = self.map.peek().get(pane) {
            return *n;
        }
        let state = self
            .store
            .layout
            .peek()
            .pane(&PaneId::new(pane))
            .map(|p| TabState::parse(&p.state))
            .unwrap_or_default();
        let nav = Nav::new(pane, state, self);
        let mut map = self.map;
        map.write().insert(pane.to_string(), nav);
        nav
    }

    /// The active tab's navigation (subscribing to which tab that is).
    pub fn active(&self) -> Nav {
        let id = active_pane(&self.store.layout.read());
        self.get(&id)
    }

    /// [`Self::active`], not subscribing.
    pub fn active_now(&self) -> Nav {
        let id = active_pane(&self.store.layout.peek());
        self.get(&id)
    }
}

fn active_pane(ws: &Workspace) -> String {
    ws.active
        .clone()
        .or_else(|| ws.panes.first().map(|p| p.id.clone()))
        .map(|p| p.0)
        .unwrap_or_default()
}

/// The tab a component is drawn in, when it is in one.
#[derive(Clone, Copy)]
pub struct InTab(pub Nav);

/// The navigation a component acts on: its tab's, or (in the sidebar and the
/// top bar) the active tab's.
pub fn use_nav() -> Nav {
    match try_consume_context::<InTab>() {
        Some(InTab(nav)) => nav,
        None => consume_context::<Navs>().active(),
    }
}

/// The kind of tab Drive draws: a place.
pub const TAB_KIND: &str = "drive.place";

fn pane_id(now_ms: u64) -> String {
    let random = crate::host::uuid();
    if !random.is_empty() {
        return format!("tab-{random}");
    }

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
    let sequence = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("tab-{now_ms}-{sequence}")
}

/// A new tab's pane, at `at`.
pub fn new_pane(at: At, title: &str) -> Pane {
    let id = pane_id(crate::host::now_ms() as u64);
    let mut pane = Pane::new(id, TAB_KIND, title);
    pane.state = TabState {
        at,
        ..TabState::default()
    }
    .encode();
    pane
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panes_opened_in_the_same_millisecond_get_distinct_ids() {
        assert_ne!(pane_id(42), pane_id(42));
    }

    #[test]
    fn a_folder_lights_the_row_it_is_under() {
        let at = |loc: &str, path: &str| Place::Location {
            loc: loc.into(),
            path: path.into(),
        };
        assert!(at("l1", "").holds(&at("l1", "Drums/Kick")));
        assert!(!at("l1", "").holds(&at("l2", "Drums")));
        assert!(Place::Drive(None).holds(&Place::Drive(Some("1@2".into()))));
        assert!(!Place::Computer("d1".into()).holds(&at("l1", "")));
        assert!(!Place::Drive(None).holds(&Place::Overview));
        let note = Place::Note("drive:note:1".into());
        assert!(Place::Notes.holds(&note) && !Place::Inbox.holds(&note));
    }

    #[test]
    fn a_tab_state_reads_back_what_it_wrote() {
        let state = TabState {
            at: At {
                place: Place::Location {
                    loc: "l1".into(),
                    path: "Drums/Kick".into(),
                },
                within: Some("other-org".into()),
            },
            view: View::List,
            sort: (Sort::Size, true),
            back: vec![(overview(), 120.5)],
            fwd: vec![(overview(), 0.0)],
        };
        assert_eq!(TabState::parse(&state.encode()), state);
    }

    fn overview() -> At {
        At {
            place: Place::Overview,
            within: None,
        }
    }

    #[test]
    fn a_step_nobody_knows_any_more_is_left_out_of_the_history() {
        let state = TabState {
            at: overview(),
            back: vec![(overview(), 1.0), (overview(), 2.0)],
            ..TabState::default()
        };
        let mut kept: serde_json::Value = serde_json::from_str(&state.encode()).unwrap();
        kept["back"][0][0]["place"] = "Gone".into();
        kept.as_object_mut().unwrap().remove("fwd");
        let read = TabState::parse(&kept.to_string());
        assert_eq!(read.at, overview());
        assert_eq!(read.back, vec![(overview(), 2.0)]);
        assert!(read.fwd.is_empty());
    }

    #[test]
    fn a_tab_keeps_the_nearest_steps_of_a_long_way() {
        let way: Trail = (0..50).map(|n| (overview(), f64::from(n))).collect();
        let kept = nearest(&way);
        assert_eq!(kept.len(), KEPT_STEPS);
        assert_eq!(kept.last(), way.last());
        assert_eq!(nearest(&kept), kept);
    }

    #[test]
    fn a_phone_lists_files_and_shows_photos_until_somebody_chooses() {
        let (phone, desk) = (true, false);
        assert!(View::Auto.is_grid(desk, || false));
        assert!(!View::Auto.is_grid(phone, || false));
        assert!(View::Auto.is_grid(phone, || true));
        assert!(View::Grid.is_grid(phone, || false));
        assert!(!View::List.is_grid(desk, || true));
    }

    #[test]
    fn a_pane_with_no_state_opens_at_the_drives_root() {
        let state = TabState::parse("");
        assert_eq!(state.at.place, Place::Drive(None));
        assert_eq!(state.at.within, None);
        assert_eq!(state.view, View::Auto);
        assert_eq!(TabState::parse("{not json"), TabState::default());
    }
}
