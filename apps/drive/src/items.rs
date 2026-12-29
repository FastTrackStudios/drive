//! A place's items as a grid or a list, sorted once, and only what is on
//! screen (and a little around it) drawn: a folder of ten thousand files
//! opens and scrolls like one of ten.
//!
//! The tab's scrolling box ([`PageBox`]) tells how far it is scrolled and how
//! big it is; the list tells how high one of its rows is (measured, so the
//! style sheet alone decides it) and draws the rows that fall in view,
//! between two empty boxes as high as the rows it left out.

use std::cmp::Ordering;
use std::ops::Range;
use std::rc::Rc;

use app_shell::ui::FormFactor;
use dioxus::html::geometry::PixelsVector2D;
use dioxus::prelude::*;
use drive_dioxus::{use_doc, use_drive};
use drive_files::{adopt, files_doc, space_doc, tree};

use crate::browser::{
    Item, KindIcon, Sort, Src, View, copies_label, date, folder_place, human, icon, sidecar_url,
    use_nav, viewable,
};
use crate::common::{Nothing, Waiting};
use crate::folder::inside;
use crate::item_menu::use_hands;

/// Drawn beyond each edge of what is seen, so a quick scroll finds rows
/// already there and the page's head can be of any height up to this.
const AROUND: f64 = 700.0;
/// The rows drawn start and end on a multiple of this: a scroll of a few
/// pixels draws nothing anew.
const STEP: usize = 6;
/// The grid's cells: the narrowest one, the gap, and the box around them
/// (`.grid` in drive.css, which draws the first frame by the same numbers).
const CELL: f64 = 124.0;
const CELL_PHONE: f64 = 100.0;
const GAP: f64 = 6.0;

// ── the tab's scrolling box ─────────────────────────────────────────────

/// How far a tab's page is scrolled and how big it is.
#[derive(Clone, Copy)]
pub struct PageBox {
    top: Signal<f64>,
    size: Signal<(f64, f64)>,
    el: Signal<Option<Rc<MountedData>>>,
    /// Where the page it has arrived at was left (scrolled to once its
    /// rows are there).
    want: Signal<Option<f64>>,
}

impl PageBox {
    pub fn new(owner: ScopeId) -> Self {
        Self {
            top: Signal::new_in_scope(0.0, owner),
            size: Signal::new_in_scope((0.0, 0.0), owner),
            el: Signal::new_in_scope(None, owner),
            want: Signal::new_in_scope(None, owner),
        }
    }

    /// How far it is scrolled now.
    pub fn top(&self) -> f64 {
        *self.top.peek()
    }

    /// Another page is shown: at its top, or where it was left.
    pub fn arrive(mut self, top: f64) {
        self.top.set(top);
        self.want.set(Some(top));
    }

    /// Scroll to where the page was left, as far as it reaches by now.
    async fn settle(self) {
        let Some(top) = *self.want.peek() else { return };
        let el = self.el.peek().clone();
        if let Some(el) = el {
            let _ = el
                .scroll(PixelsVector2D::new(0.0, top), ScrollBehavior::Instant)
                .await;
        }
    }

    fn resized(mut self, width: f64, height: f64) {
        if width > 0.0 && *self.size.peek() != (width, height) {
            self.size.set((width, height));
        }
    }
}

/// The box a tab's page scrolls in.
#[component]
pub fn Scroller(children: Element) -> Element {
    let page = use_nav().page;
    // A page arrived at: its top (or where it was left), once it is drawn.
    use_effect(move || {
        if (page.want)().is_some() {
            spawn(page.settle());
        }
    });
    rsx! {
        div {
            class: "content",
            onmounted: move |e: MountedEvent| {
                let mut page = page;
                page.el.set(Some(e.data()));
                spawn(async move {
                    if let Ok(rect) = e.data().get_client_rect().await {
                        page.resized(rect.size.width, rect.size.height);
                    }
                });
            },
            // A browser says when the box changes size; Blitz does not, and
            // tells it with each scroll instead.
            onresize: move |e| {
                if let Ok(size) = e.data().get_content_box_size() {
                    page.resized(size.width, size.height);
                }
            },
            onscroll: move |e: ScrollEvent| {
                let mut page = page;
                let top = e.data().scroll_top();
                if *page.top.peek() != top {
                    page.top.set(top);
                }
                page.resized(f64::from(e.data().client_width()), f64::from(e.data().client_height()));
            },
            {children}
        }
    }
}

// ── which rows are on screen ────────────────────────────────────────────

/// The rows to draw of `rows`, each `pitch` high, that begin `before`
/// pixels down a page scrolled to `top` in a box `height` high.
fn in_view(rows: usize, pitch: f64, before: f64, top: f64, height: f64) -> Range<usize> {
    let at = |y: f64| (y / pitch).max(0.0);
    let first = at(top - before - AROUND).floor() as usize / STEP * STEP;
    let last = (at(top - before + height + AROUND).ceil() as usize).div_ceil(STEP) * STEP;
    let last = last.min(rows);
    first.min(last)..last
}

/// How many cells stand side by side in a grid this wide.
fn columns(width: f64) -> usize {
    let phone = width < 600.0;
    let (cell, pad) = if phone {
        (CELL_PHONE, 16.0)
    } else {
        (CELL, 28.0)
    };
    (((width - pad + GAP) / (cell + GAP)).floor() as usize).max(1)
}

// ── their order ─────────────────────────────────────────────────────────

/// Names as people order them: letters whatever their case, numbers by
/// their value (`Take 2` before `Take 10`).
pub fn natural(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) if p.is_ascii_digit() && q.is_ascii_digit() => {
                let (p, q) = (digits(&mut x), digits(&mut y));
                let by_value = p.len().cmp(&q.len()).then_with(|| p.cmp(&q));
                if by_value != Ordering::Equal {
                    return by_value;
                }
            }
            (Some(p), Some(q)) => {
                let order = p.to_lowercase().cmp(q.to_lowercase());
                if order != Ordering::Equal {
                    return order;
                }
                x.next();
                y.next();
            }
        }
    }
}

/// The run of digits next in `s`, without its leading zeros.
fn digits(s: &mut std::iter::Peekable<std::str::Chars>) -> String {
    let mut run = String::new();
    while let Some(d) = s.next_if(char::is_ascii_digit) {
        if d != '0' || !run.is_empty() {
            run.push(d);
        }
    }
    run
}

/// Folders first, then by `sort`; equal ones by name.
pub fn sort_items(items: &mut [Item], sort: Sort, desc: bool) {
    items.sort_by(|a, b| {
        let by_name = || natural(&a.name, &b.name);
        let order = match sort {
            Sort::Name => by_name(),
            Sort::Kind => a.kind.name.cmp(&b.kind.name),
            Sort::Size => a.size.cmp(&b.size),
            Sort::Modified => a.mtime.cmp(&b.mtime),
        };
        let order = if desc { order.reverse() } else { order };
        b.dir.cmp(&a.dir).then(order).then_with(by_name)
    });
}

// ── the list ────────────────────────────────────────────────────────────

/// Items as a grid or a list, sorted, folders first.
#[component]
pub fn Items(
    items: ReadSignal<Vec<Item>>,
    show_at: bool,
    /// Said when there are none (empty: nothing is drawn).
    empty: String,
    /// The picture over it.
    #[props(default = "Folder".to_string())]
    icon: String,
    loading: bool,
) -> Element {
    let mut nav = use_nav();
    let sorted = use_memo(move || {
        let (sort, desc) = (nav.sort)();
        let mut list = items.read().clone();
        sort_items(&mut list, sort, desc);
        let list = Rc::new(list);
        nav.visible.set(list.clone());
        list
    });
    let list = sorted.read().clone();
    if list.is_empty() {
        return rsx! {
            if loading {
                Waiting {}
            } else if !empty.is_empty() {
                Nothing { icon, words: empty }
            }
        };
    }
    let grid = (nav.view)() == View::Grid;
    rsx! {
        // Another view is another box: its rows are measured afresh.
        Rows { key: "{grid}", with_at: show_at || list.iter().any(tells_where), list: Listed(list), show_at, grid }
    }
}

/// Whether an item says where it is even in its own folder (one an
/// adoption put there).
fn tells_where(i: &Item) -> bool {
    matches!(i.src, Src::Logical { .. }) && !i.at.is_empty()
}

/// The sorted items: the same list is the same `Rc`.
#[derive(Clone)]
struct Listed(Rc<Vec<Item>>);

impl PartialEq for Listed {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[component]
fn Rows(
    list: Listed,
    show_at: bool,
    /// Room for where an item is, under its name (every row is one height).
    with_at: bool,
    grid: bool,
) -> Element {
    let nav = use_nav();
    let page = nav.page;
    // The space the items are in (a project another org shared: that org).
    let org = use_drive().org.clone();
    let space = (nav.within)().unwrap_or_else(|| org.clone());
    let hands = use_hands(&space);
    let on_menu = use_callback(move |(item, at): (Item, (f64, f64))| hands.item_menu(&item, at));
    // How much is in the Drive's folders is known without asking anyone.
    let (drive, reg) = (use_doc(files_doc(&org)), use_doc(space_doc(&org)));
    let kept = use_memo(move || adopt::adoptions(&reg.loro()));
    let files = nav.within.read().is_none().then(|| (drive.loro(), kept()));
    // One row's height with the gap after it, and how far down the page the
    // first row is: measured once drawn, close to it before that.
    let mut pitch = use_signal(|| if grid { 171.0 } else { 40.0 });
    let mut before = use_signal(|| 60.0);
    let list = list.0;
    let len = list.len();
    let across = use_memo(move || {
        let (width, _) = (page.size)();
        if !grid || width == 0.0 {
            1
        } else {
            columns(width)
        }
    });
    // Its size unknown yet (the first frame): the grid is drawn as wide as
    // it likes, for a screenful of any window.
    let unmeasured = (page.size)().0 == 0.0;
    let across = if grid && unmeasured { 8 } else { across() };
    let rows = len.div_ceil(across);
    let count = use_signal(|| rows);
    if *count.peek() != rows {
        let mut count = count;
        count.set(rows);
    }
    let range = use_memo(move || {
        let height = (page.size)().1;
        let height = if height == 0.0 { 1200.0 } else { height };
        in_view(count(), pitch(), before(), (page.top)(), height)
    });
    let shown = range();
    let above = shown.start as f64 * pitch();
    let below = rows.saturating_sub(shown.end) as f64 * pitch();
    let gap = if grid { GAP } else { 0.0 };
    let picked = (nav.selected)().map(|i| i.key());
    let from = (shown.start * across).min(len);
    let to = (shown.end * across).min(len);
    let style = if grid && !unmeasured {
        format!("grid-template-columns: repeat({across}, minmax(0, 1fr))")
    } else {
        String::new()
    };
    rsx! {
        div {
            class: format!("{}{}", if grid { "grid" } else { "list" }, if with_at { " wheres" } else { "" }),
            style: "{style}",
            role: "listbox",
            // How far down the page the rows begin (its head can be of any
            // height), and, back on a page, where it was left.
            onmounted: move |e: MountedEvent| async move {
                let el = page.el.peek().clone();
                let (Ok(own), Some(el)) = (e.data().get_client_rect().await, el) else { return };
                if let Ok(outer) = el.get_client_rect().await {
                    let scrolled = el.get_scroll_offset().await.map_or(0.0, |o| o.y);
                    before.set((own.origin.y - outer.origin.y + scrolled).max(0.0));
                }
                page.settle().await;
                let mut want = page.want;
                want.set(None);
            },
            if !grid {
                ListHead {}
            }
            if above > 0.0 {
                div { class: "unseen", style: "height: {above - gap}px" }
            }
            for i in list[from..to].iter().cloned() {
                ItemCell {
                    key: "{i.key()}",
                    on: picked.as_deref() == Some(i.key().as_str()),
                    holds: holds(files.as_ref(), &i),
                    item: i,
                    space: space.clone(),
                    grid,
                    show_at,
                    on_menu,
                    on_height: move |height: f64| {
                        if height > 8.0 && (*pitch.peek() - height - gap).abs() > 0.5 {
                            pitch.set(height + gap);
                        }
                    },
                }
            }
            if below > 0.0 {
                div { class: "unseen", style: "height: {below - gap}px" }
            }
        }
    }
}

/// How many things are in a folder of the Drive (`None`: not one of ours),
/// the folders on computers that show in it among them.
fn holds(files: Option<&(loro::LoroDoc, Vec<adopt::Adoption>)>, i: &Item) -> Option<usize> {
    let (files, kept) = files?;
    match &i.src {
        Src::Tree { id, .. } if i.dir => {
            let id = tree::parse_id(id)?;
            let own = tree::count(files, Some(id));
            if kept.is_empty() {
                return Some(own);
            }
            let more = adopt::names_in(kept, &tree::path_of(files, id));
            let new = |name: &str| tree::lookup(files, Some(id), name).is_none();
            Some(own + more.iter().filter(|(name, _)| new(name)).count())
        }
        _ => None,
    }
}

/// The list's columns: a press sorts by one, another turns it round.
#[component]
fn ListHead() -> Element {
    let nav = use_nav();
    let (sort, desc) = (nav.sort)();
    let column = |label: &'static str, class: &'static str, by: Sort, first: bool| {
        let on = sort == by;
        rsx! {
            button {
                class: if on { "{class} on" } else { "{class}" },
                "aria-sort": if !on { "none" } else if desc { "descending" } else { "ascending" },
                onclick: move |_| nav.set_sort((by, if on { !desc } else { first })),
                "{label}"
                if on {
                    span { class: "lsort", if desc { "↓" } else { "↑" } }
                }
            }
        }
    };
    rsx! {
        div { class: "lhead",
            {column("Name", "lname", Sort::Name, false)}
            {column("Kind", "lkind", Sort::Kind, false)}
            {column("Size", "lsize", Sort::Size, true)}
            {column("Modified", "ldate", Sort::Modified, true)}
            span { class: "lcopies", "Copies" }
        }
    }
}

/// Names longer than this are cut in the middle when there is no room.
const LONG_NAME: usize = 22;
/// What is kept of a long name's end, at most.
const NAME_END: usize = 12;

/// A long name in two: a start that may be cut short, and an end that always
/// shows, since it is the end that tells two takes apart (a number, the
/// extension). The end begins at a word when one begins there.
fn name_parts(name: &str) -> (&str, &str) {
    if name.chars().count() <= LONG_NAME {
        return (name, "");
    }
    let from = name
        .char_indices()
        .rev()
        .nth(NAME_END - 1)
        .map_or(0, |(at, _)| at);
    let tail = &name[from..];
    let word = tail
        .char_indices()
        .find(|(_, c)| matches!(c, ' ' | '_' | '-'))
        .map(|(at, c)| at + if c == ' ' { 0 } else { c.len_utf8() })
        .filter(|at| tail[*at..].chars().count() >= 5);
    name.split_at(from + word.unwrap_or(0))
}

/// An item's name, its end always in sight.
#[component]
fn Name(class: String, name: String) -> Element {
    let (start, end) = name_parts(&name);
    if end.is_empty() {
        return rsx! {
            span { class: "{class}", title: "{name}", "{name}" }
        };
    }
    rsx! {
        span { class: "{class} cut", title: "{name}",
            span { class: "nstart", "{start}" }
            span { class: "nend", "{end}" }
        }
    }
}

/// One item: a cell of the grid or a row of the list. A press opens a
/// folder and picks a file; a second one looks into the file.
#[component]
fn ItemCell(
    item: Item,
    space: String,
    on: bool,
    grid: bool,
    show_at: bool,
    /// How many things are in it, when that is known.
    holds: Option<usize>,
    /// Its menu, asked for at a point of the window.
    on_menu: EventHandler<(Item, (f64, f64))>,
    /// Its height as drawn.
    on_height: EventHandler<f64>,
) -> Element {
    let mut nav = use_nav();
    let shell = app_shell::ui::use_shell();
    let i = item;
    let away = !i.online && i.available.is_none() && !i.dir && !matches!(i.src, Src::Doc { .. });
    let class = format!(
        "{}{}{}",
        if grid { "cell" } else { "row" },
        if on { " on" } else { "" },
        if away { " away" } else { "" }
    );
    let at = (show_at || tells_where(&i)).then(|| i.at.clone());
    // A folder in a new tab (⌘/Ctrl-click; its menu has it too).
    let in_tab = move |i: &Item| {
        if let Some(place) = folder_place(i) {
            let within = nav.within.peek().clone();
            crate::shell::open_tab(shell, crate::nav::At { place, within }, &i.name);
        }
    };
    let mut open = move |i: Item| match folder_place(&i) {
        Some(p) => nav.go(p),
        None => nav.selected.set(Some(i)),
    };
    let (press, look, menu) = (i.clone(), i.clone(), i.clone());
    let size = match holds {
        Some(n) => inside(n),
        None if i.dir => String::new(),
        None => human(i.size),
    };
    // A sound's picture is its waveform: no more than a dash in a list.
    let sound = i.kind.id == "audio" || i.kind.parent == "audio";
    let thumb = (grid || !sound)
        .then(|| sidecar_url(&i, &space, drive_sidecars::Kind::Thumb256))
        .flatten();
    rsx! {
        div {
            class: "{class}",
            role: "option",
            "aria-selected": on,
            onmounted: move |e: MountedEvent| async move {
                if let Ok(rect) = e.data().get_client_rect().await {
                    on_height.call(rect.size.height);
                }
            },
            onclick: move |e: MouseEvent| {
                let m = e.modifiers();
                if press.dir && (m.meta() || m.ctrl()) {
                    in_tab(&press);
                } else {
                    open(press.clone());
                }
            },
            ondoubleclick: move |_| {
                if !look.dir && viewable(&look) {
                    nav.selected.set(Some(look.clone()));
                    nav.preview.set(true);
                }
            },
            oncontextmenu: move |e: MouseEvent| {
                e.prevent_default();
                let p = e.client_coordinates();
                // On a phone its details would come up over the menu.
                if shell.form() != FormFactor::Phone {
                    nav.selected.set(Some(menu.clone()));
                }
                on_menu.call((menu.clone(), (p.x, p.y)));
            },
            KindIcon { icon: icon(&i.kind.icon), thumb, class: if sound { "sound" } else { "" } }
            if grid {
                Name { class: "cname", name: i.name.clone() }
                span { class: "csub", "{size}" }
                if let Some(at) = at {
                    span { class: "cat", "{at}" }
                }
            } else {
                span { class: "lname",
                    Name { class: "nm", name: i.name.clone() }
                    if let Some(at) = at {
                        span { class: "cat", "{at}" }
                    }
                }
                span { class: "lkind", "{i.kind.name}" }
                span { class: "lsize", "{size}" }
                span { class: "ldate", "{date(i.mtime)}" }
                span { class: "lcopies",
                    if let Some((label, cls)) = copies_label(&i) {
                        span { class: "chip {cls}", "{label}" }
                    }
                    if i.available.is_some() && matches!(i.src, Src::Index { .. }) {
                        span { class: "chip any", title: "Opens even while its computer is off", "anywhere" }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_in_names_go_by_their_value() {
        let mut names = [
            "Take 10", "take 2", "Take 1", "Åben", "Take 02b", "Zebra", "Take",
        ];
        names.sort_by(|a, b| natural(a, b));
        assert_eq!(
            names,
            [
                "Take", "Take 1", "take 2", "Take 02b", "Take 10", "Zebra", "Åben"
            ]
        );
        // One order for every pair, whichever comes first.
        assert_eq!(natural("a", "A"), natural("A", "a").reverse());
    }

    #[test]
    fn only_the_rows_near_the_screen_are_drawn() {
        // Ten thousand rows of 40 px, 60 px of head, a screen of 800.
        let top = in_view(10_000, 40.0, 60.0, 0.0, 800.0);
        assert_eq!(top.start, 0);
        assert!(top.end < 50, "{top:?}");
        let middle = in_view(10_000, 40.0, 60.0, 200_000.0, 800.0);
        assert!(
            middle.contains(&5_000) && middle.contains(&5_020),
            "{middle:?}"
        );
        assert!(middle.len() < 70, "{middle:?}");
        let end = in_view(10_000, 40.0, 60.0, 400_000.0, 800.0);
        assert_eq!(end.end, 10_000);
        // Scrolled past a list that has become short: nothing, no panic.
        assert!(in_view(3, 40.0, 60.0, 400_000.0, 800.0).is_empty());
        assert_eq!(in_view(3, 40.0, 60.0, 0.0, 800.0), 0..3);
    }

    #[test]
    fn a_few_pixels_of_scroll_draw_nothing_anew() {
        let a = in_view(10_000, 40.0, 60.0, 9_010.0, 800.0);
        assert_eq!(a, in_view(10_000, 40.0, 60.0, 9_030.0, 800.0));
    }

    #[test]
    fn a_long_name_keeps_the_end_that_tells_it_apart() {
        assert_eq!(name_parts("Paper Boats.wav"), ("Paper Boats.wav", ""));
        assert_eq!(
            name_parts("Paper Boats lead vocal take 12.wav"),
            ("Paper Boats lead vocal", " take 12.wav")
        );
        assert_eq!(
            name_parts("paper_boats_lead_vocal_double_07.wav"),
            ("paper_boats_lead_vocal_double_", "07.wav")
        );
        // No word begins there: the last of it, whole letters only.
        let (start, end) = name_parts("ååååååååååååååååååååååååååå.wav");
        assert_eq!((start.chars().count(), end.chars().count()), (19, 12));
        assert_eq!(name_parts("Session backup from Tuesday-1.wav").1, "1.wav");
        // Not less than that: an extension alone tells nothing.
        assert_eq!(
            name_parts("Session backup from (Tuesday).wav").1,
            "Tuesday).wav"
        );
    }

    #[test]
    fn a_folder_counts_the_folders_on_computers_that_show_in_it() {
        let d = loro::LoroDoc::new();
        let band = tree::mkdir(&d, None, "Band").unwrap();
        tree::mkdir(&d, Some(band), "Takes").unwrap();
        let empty = tree::mkdir(&d, None, "Empty").unwrap();
        let kept = |at: &str| adopt::Adoption {
            at: at.into(),
            location: "l1".into(),
            sub: String::new(),
            by: "d1".into(),
            added: 1,
        };
        let kinds = drive_spine::kinds::Kinds::load(&loro::LoroDoc::new());
        let folder = |id: loro::TreeID| Item {
            name: "Band".into(),
            dir: true,
            size: 0,
            mtime: 0,
            kind: kinds.of_file("Band", true).clone(),
            src: Src::Tree {
                id: tree::id_string(id),
                hash: String::new(),
            },
            at: String::new(),
            online: true,
            copies: 0,
            kept: None,
            available: None,
        };
        let own = (d.clone(), Vec::new());
        assert_eq!(holds(Some(&own), &folder(band)), Some(1));
        assert_eq!(holds(Some(&own), &folder(empty)), Some(0));
        // One in a folder that is there, one beside it, one elsewhere.
        let with = (
            d,
            ["Band/Takes/Old", "Band/Mixes", "Other"].map(kept).to_vec(),
        );
        assert_eq!(holds(Some(&with), &folder(band)), Some(2));
        assert_eq!(holds(Some(&with), &folder(empty)), Some(0));
        assert_eq!(holds(None, &folder(band)), None);
    }

    #[test]
    fn a_grid_has_as_many_columns_as_its_style_sheet_draws() {
        assert_eq!(columns(390.0), 3);
        assert_eq!(columns(834.0), 6);
        assert_eq!(columns(80.0), 1);
    }
}
