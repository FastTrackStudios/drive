//! What a dialog is looking at: the folder, the search, the rows and what
//! is chosen. One [`Look`] is shared by all its parts, in signals, so each
//! part is drawn again only when what it shows changes.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;

use dioxus::html::ScrollBehavior;
use dioxus::html::geometry::PixelsVector2D;
use dioxus::prelude::*;
use drive_files::tree::{self, Entry};
use drive_spine::SPINE;
use drive_spine::kinds::Kinds;

use super::Picked;
use super::model::{self, DRAWN, Filter, Places, Row, Seen, Where};
use crate::loro::TreeID;
use crate::{Doc, Status, use_doc, use_drive};

thread_local! {
    /// The folder last looked at in this process: where the next dialog
    /// starts when its app says nothing.
    static LAST: RefCell<String> = const { RefCell::new(String::new()) };
}

/// An element on the page, once it is there.
pub type Handle = Signal<Option<Rc<MountedData>>>;

/// Put the keyboard in an element.
pub fn focus(handle: Handle) {
    spawn(async move {
        let element = handle.peek().clone();
        if let Some(element) = element {
            let _ = element.set_focus(true).await;
        }
    });
}

/// A document has all there is to show: the node has answered, or there is
/// no node to ask and this device's copy has loaded.
fn settled(doc: &Doc, status: Status) -> bool {
    doc.synced() || (status == Status::Offline && doc.restored())
}

/// Where to begin: the folder reached now, and the path still to follow
/// when the tree is not all here yet.
fn begin(files: &Doc, start: &str) -> (Option<TreeID>, Option<String>) {
    let path = if start.is_empty() {
        LAST.with_borrow(String::clone)
    } else {
        start.to_string()
    };
    let (at, whole) = model::reach(&files.peek(), &path);
    (at, (!whole).then_some(path))
}

/// A move of the keyboard through the rows.
#[derive(Clone, Copy)]
pub enum Step {
    By(isize),
    First,
    Last,
}

/// Where the list has to scroll once it is drawn.
#[derive(Clone, Copy, PartialEq)]
enum Show {
    Still,
    Top,
    Row(TreeID),
}

/// The list as it stands on the screen, in pixels.
struct View {
    top: f64,
    height: f64,
    row: f64,
}

#[derive(Clone, Copy, PartialEq)]
pub struct Look {
    /// The file tree and the space's registry.
    docs: CopyValue<(Doc, Doc)>,
    pub folder: Signal<Option<TreeID>>,
    /// The start folder, while the tree does not lead to it yet.
    wanted: Signal<Option<String>>,
    pub query: Signal<String>,
    pub chosen: Signal<Vec<TreeID>>,
    /// The row the keyboard is on.
    pub at: Signal<Option<TreeID>>,
    /// The first row on the screen, to the nearest eight.
    first: Signal<usize>,
    show: Signal<Show>,
    /// The last press came from a finger or a pen.
    pub touch: CopyValue<bool>,
    /// When the dialog came up, or its folder last changed.
    moved: CopyValue<f64>,
    pub list: Handle,
    /// As tall as one row.
    pub ruler: Handle,
    pub field: Handle,
    pub kinds: Memo<Kinds>,
    pub filter: Memo<Filter>,
    places: Memo<Places>,
    way: Memo<Option<Vec<(TreeID, String)>>>,
    /// Everything in the folder, offered or not.
    pub entries: Memo<Rc<Vec<Entry>>>,
    pub searching: Memo<bool>,
    pub rows: Memo<Rc<Vec<Row>>>,
    pub loading: Memo<bool>,
    pub many: bool,
}

/// Look through the Drive for files of the `asked` kinds, from the folder
/// `start`. `this` is this computer's device id.
pub fn use_look(asked: Vec<String>, start: &str, this: Option<String>, many: bool) -> Look {
    let ctx = use_drive();
    let status = ctx.status;
    let files = use_doc(drive_files::files_doc(&ctx.org));
    let registry = use_doc(drive_files::space_doc(&ctx.org));
    let spine = use_doc(SPINE);
    let docs = use_hook(|| CopyValue::new((files.clone(), registry.clone())));

    let (at, rest) = use_hook(|| begin(&files, start));
    let folder = use_signal(|| at);
    let wanted = use_signal(|| rest);
    let query = use_signal(String::new);

    let kinds = use_memo(move || Kinds::load(&spine.loro()));
    let filter = use_memo(use_reactive!(|asked| Filter::new(&asked, &kinds.read())));
    let places = use_memo(use_reactive!(|this| {
        let up: HashSet<String> = registry
            .others()
            .into_iter()
            .filter_map(|p| Some(p.data.get("device")?.as_str()?.to_string()))
            .collect();
        Places::read(&registry.loro(), up, this, settled(&registry, status()))
    }));

    let way = use_memo({
        let files = files.clone();
        move || model::trail(&files.loro(), folder())
    });
    let entries = use_memo({
        let files = files.clone();
        move || Rc::new(tree::children(&files.loro(), folder()))
    });
    let searching = use_memo(move || !query.read().trim().is_empty());
    // All there is under the folder, read once for a whole search.
    let below = use_memo({
        let files = files.clone();
        move || {
            if !searching() {
                return Rc::new(Vec::new());
            }
            let base = model::path(&way().unwrap_or_default());
            Rc::new(model::below(
                &files.loro(),
                folder(),
                &base,
                &filter.read(),
                &kinds.read(),
            ))
        }
    });
    let rows = use_memo(move || {
        // Read these first: what `below` is made of has to be fresh before
        // it is.
        let (base, searching) = (model::path(&way().unwrap_or_default()), searching());
        Rc::new(if searching {
            model::matching(&below(), &query.read())
        } else {
            model::rows(&entries(), &base, &filter.read(), &kinds.read())
        })
    });
    let loading = use_memo({
        let files = files.clone();
        move || wanted.read().is_some() || (entries.read().is_empty() && !settled(&files, status()))
    });

    let look = Look {
        docs,
        folder,
        wanted,
        query,
        chosen: use_signal(Vec::new),
        at: use_signal(|| None),
        first: use_signal(|| 0),
        show: use_signal(|| Show::Still),
        touch: use_hook(|| CopyValue::new(false)),
        moved: use_hook(|| CopyValue::new(crate::env::now_ms())),
        list: use_signal(|| None),
        ruler: use_signal(|| None),
        field: use_signal(|| None),
        kinds,
        filter,
        places,
        way,
        entries,
        searching,
        rows,
        loading,
        many,
    };
    use_way_there(look, files, status);
    use_showing(look);
    look
}

/// Follow the start folder as the tree arrives, remember where the dialog
/// is, and leave a folder that somebody removes.
fn use_way_there(mut look: Look, files: Doc, status: Signal<Status>) {
    use_effect(move || {
        let tree = files.loro();
        let all = settled(&files, status());
        let Some(path) = look.wanted.peek().clone() else {
            return;
        };
        let (at, whole) = model::reach(&tree, &path);
        if whole || all {
            look.folder.set(at);
            look.wanted.set(None);
        }
    });
    use_effect(move || match (look.way)() {
        None => look.reset(None),
        Some(way) if look.wanted.read().is_none() => LAST.set(model::path(&way)),
        Some(_) => {}
    });
}

/// Scroll to where the last move asked, once the rows are drawn.
fn use_showing(mut look: Look) {
    use_effect(move || {
        let rows = (look.rows)();
        let row = match (look.show)() {
            Show::Still => return,
            Show::Top => None,
            // Not among the rows yet: it is on its way.
            Show::Row(id) => match rows.iter().position(|r| r.id == id) {
                Some(i) => Some(i),
                None => return,
            },
        };
        look.show.set(Show::Still);
        spawn(async move {
            look.scroll_to(row).await;
        });
    });
}

impl Look {
    // ── moving ──────────────────────────────────────────────────────────

    /// Open a folder (`None`: the top).
    pub fn go(self, to: Option<TreeID>) {
        self.reset(to);
        focus(self.list);
    }

    fn reset(mut self, to: Option<TreeID>) {
        self.wanted.set(None);
        self.search("");
        self.folder.set(to);
        self.moved.set(crate::env::now_ms());
    }

    /// Open the folder a thing is in, with the thing chosen.
    pub fn go_to(mut self, id: TreeID) {
        let parent = tree::parent_of(&self.docs.peek().0.peek(), id);
        self.go(parent);
        self.at.set(Some(id));
        self.show.set(Show::Row(id));
        if !*self.touch.peek() {
            self.chosen.set(vec![id]);
        }
    }

    /// One step back: out of the search, or to the folder this one is in.
    pub fn up(self) {
        if (self.searching)() {
            self.search("");
            focus(self.list);
            return;
        }
        let folder = *self.folder.peek();
        if let Some(folder) = folder {
            self.go_to(folder);
        }
    }

    /// Search for `text` in the folder and all under it (empty: stop).
    pub fn search(mut self, text: &str) {
        self.query.set(text.to_string());
        self.chosen.set(Vec::new());
        self.at.set(None);
        self.first.set(0);
        self.show.set(Show::Top);
    }

    /// Whether what is on the screen has only just come up, so a second tap
    /// was meant for what was there before.
    pub fn just_moved(&self) -> bool {
        crate::env::now_ms() - *self.moved.peek() < 350.0
    }

    /// The folders from the top down to this one.
    pub fn trail(&self) -> Vec<(TreeID, String)> {
        (self.way)().unwrap_or_default()
    }

    /// Make a folder here. `None`: the document refused it.
    pub fn mkdir(&self, name: &str) -> Option<TreeID> {
        let parent = *self.folder.peek();
        let files = self.docs.peek().0.clone();
        files
            .edit(|d| tree::mkdir(d, parent, name))
            .inspect_err(|error| tracing::warn!(%error, "could not make a folder"))
            .ok()
    }

    // ── choosing ────────────────────────────────────────────────────────

    /// Move the keyboard through the rows, choosing where it lands
    /// (`extend`: and everything on the way there).
    pub fn step(mut self, step: Step, extend: bool) {
        let rows = (self.rows)();
        let Some(last) = rows.len().checked_sub(1) else {
            return;
        };
        let at = *self.at.peek();
        let at = at.and_then(|id| rows.iter().position(|r| r.id == id));
        let to = match (step, at) {
            (Step::First, _) => 0,
            (Step::Last, _) => last,
            (Step::By(n), Some(i)) => i.saturating_add_signed(n).min(last),
            (Step::By(n), None) if n < 0 => last,
            (Step::By(_), None) => 0,
        };
        if extend && self.many {
            self.choose_to(to);
        } else {
            self.choose(&rows[to]);
        }
        self.at.set(Some(rows[to].id));
        self.show.set(Show::Row(rows[to].id));
    }

    /// Choose this row and no other. One that cannot be had is only where
    /// the keyboard is.
    pub fn choose(mut self, row: &Row) {
        let can = self.can_open(row);
        self.at.set(Some(row.id));
        self.chosen.set(can.then_some(row.id).into_iter().collect());
    }

    /// Add this file to the chosen ones, or take it out.
    pub fn toggle(mut self, row: &Row) {
        self.at.set(Some(row.id));
        if row.dir || !self.can_open(row) {
            return;
        }
        let mut ids: Vec<TreeID> = self
            .chosen_rows()
            .iter()
            .filter(|r| !r.dir)
            .map(|r| r.id)
            .collect();
        match ids.iter().position(|id| *id == row.id) {
            Some(i) => {
                ids.remove(i);
            }
            None => ids.push(row.id),
        }
        self.chosen.set(ids);
    }

    /// Choose every file from the first chosen one to row `to`.
    pub fn choose_to(mut self, to: usize) {
        let rows = (self.rows)();
        // The list may have got shorter since that row was drawn.
        if to >= rows.len() {
            return;
        }
        let first = self.chosen.peek().first().copied();
        let from = first
            .and_then(|id| rows.iter().position(|r| r.id == id))
            .unwrap_or(to);
        let mut span: Vec<&Row> = rows[from.min(to)..=from.max(to)].iter().collect();
        if from > to {
            span.reverse();
        }
        let ids: Vec<TreeID> = span
            .into_iter()
            .filter(|r| !r.dir && self.can_open(r))
            .map(|r| r.id)
            .collect();
        self.chosen.set(ids);
    }

    /// The chosen rows, in the order they are listed.
    pub fn chosen_rows(&self) -> Vec<Row> {
        let chosen: HashSet<TreeID> = self.chosen.read().iter().copied().collect();
        if chosen.is_empty() {
            return Vec::new();
        }
        let rows = (self.rows)();
        rows.iter()
            .filter(|r| chosen.contains(&r.id))
            .cloned()
            .collect()
    }

    /// Whether a row can be opened now: a folder, or a file that can be had.
    pub fn can_open(&self, row: &Row) -> bool {
        row.dir || self.place(row).can_open()
    }

    fn place(&self, row: &Row) -> Where {
        let docs = self.docs.peek();
        self.places
            .read()
            .find(&docs.0.peek(), &docs.1.peek(), row.id, &row.hash)
    }

    /// A file as its app is told of it.
    pub fn picked(&self, row: &Row) -> Picked {
        let id = tree::id_string(row.id);
        Picked {
            target: format!("file:{id}"),
            id,
            path: row.path.clone(),
            name: row.name.clone(),
            size: row.size,
            hash: row.hash.clone(),
            here: self.place(row) == Where::Here,
        }
    }

    // ── drawing ─────────────────────────────────────────────────────────

    /// The rows to draw and which of all rows is the first of them. Only
    /// these are looked up in the documents, so a folder of thousands costs
    /// what a short one does.
    pub fn seen(&self) -> (usize, Vec<Seen>) {
        let rows = (self.rows)();
        let from = model::window((self.first)(), rows.len());
        let docs = self.docs.peek();
        let (files, registry) = (docs.0.loro(), docs.1.loro());
        let (places, filter) = (self.places.read(), self.filter.read());
        let seen = rows
            .iter()
            .skip(from)
            .take(DRAWN)
            .map(|r| model::see(r, &files, &registry, &places, &filter))
            .collect();
        (from, seen)
    }

    /// Draw the rows that are on the screen now.
    pub async fn follow_scroll(self) {
        if let Some(view) = self.view().await {
            self.draw_from(view.top / view.row);
        }
    }

    fn draw_from(mut self, row: f64) {
        let first = row.max(0.0) as usize / 8 * 8;
        if *self.first.peek() != first {
            self.first.set(first);
        }
    }

    async fn view(self) -> Option<View> {
        let (list, ruler) = (self.list.peek().clone()?, self.ruler.peek().clone()?);
        let top = list.get_scroll_offset().await.ok()?.y;
        let height = list.get_client_rect().await.ok()?.height();
        let row = ruler.get_client_rect().await.ok()?.height();
        (row >= 1.0).then_some(View { top, height, row })
    }

    /// Scroll to the top, or just as far as it takes to show a row.
    async fn scroll_to(self, row: Option<usize>) {
        let list = self.list.peek().clone();
        let Some(list) = list else { return };
        let mut to = 0.0;
        if let Some(row) = row {
            let Some(view) = self.view().await else {
                return;
            };
            to = row as f64 * view.row;
            if to >= view.top && to + view.row <= view.top + view.height {
                return;
            }
            if to > view.top {
                to += view.row - view.height;
            }
            self.draw_from(to / view.row);
        }
        let _ = list
            .scroll(PixelsVector2D::new(0.0, to), ScrollBehavior::Instant)
            .await;
    }
}
